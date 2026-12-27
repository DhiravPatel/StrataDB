//! Client connections over real sockets: slow and silent clients, the
//! connection cap, clients that disconnect or stop reading, and the shutdown
//! deadline (`stratadb_server::net::serve`).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::routing::get;
use axum::Router;
use hyper::service::Service as _;
use hyper_util::service::TowerToHyperService;
use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::net::{self, ClientListener, ConnLimits, ConnStats};
use stratadb_server::query_log::{QueryLog, QueryLogConfig};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

/// Far longer than any limit set here: only a missing limit reaches it.
const STUCK: Duration = Duration::from_secs(60);

struct Serving {
    addr: SocketAddr,
    stats: Arc<ConnStats>,
    stop: oneshot::Sender<()>,
    /// Connections closed at the shutdown deadline.
    done: JoinHandle<usize>,
}

async fn serve(app: Router, limits: ConnLimits, stats: Arc<ConnStats>) -> Serving {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let counted = Arc::clone(&stats);
    let done = tokio::spawn(async move {
        let listener = ClientListener::new(listener, &limits, Arc::clone(&counted));
        net::serve(listener, app, &limits, &counted, async {
            let _ = stopped.await;
        })
        .await
    });
    Serving {
        addr,
        stats,
        stop,
        done,
    }
}

impl Serving {
    /// The value of one series of the connection metrics.
    fn metric(&self, series: &str) -> u64 {
        let mut text = String::new();
        self.stats.render(&mut text);
        text.lines()
            .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("no {series} in {text}"))
            .parse()
            .unwrap()
    }
}

/// Well over what the socket buffers on both sides hold together.
const BIG: usize = 1_500_000;

/// `/` answers at once, `/slow` after a second, `/never` not at all; `/big`
/// has [`BIG`] bytes.
async fn toy(limits: ConnLimits) -> Serving {
    let app = Router::new()
        .route("/", get(|| async { "hello" }))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                "slow"
            }),
        )
        .route("/never", get(std::future::pending::<&'static str>))
        .route("/big", get(|| async { vec![b'x'; BIG] }));
    serve(app, limits, Arc::default()).await
}

/// One keep-alive request; the response is read up to the end of `want`.
async fn get_ok(c: &mut TcpStream, path: &str, want: &str) {
    c.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut text = String::new();
    let mut buf = [0u8; 1024];
    while !text.ends_with(want) {
        let n = timeout(STUCK, c.read(&mut buf)).await.unwrap().unwrap();
        assert!(n > 0, "closed after {text:?}");
        text.push_str(std::str::from_utf8(&buf[..n]).unwrap());
    }
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
}

/// What the server still sends until it closes the connection.
async fn until_closed(c: &mut TcpStream) -> Vec<u8> {
    let mut buf = Vec::new();
    // A reset is a close too.
    let _ = timeout(STUCK, c.read_to_end(&mut buf))
        .await
        .expect("the server keeps the connection open");
    buf
}

#[tokio::test(flavor = "multi_thread")]
async fn slow_heads_and_idle_connections_are_closed() {
    let s = toy(ConnLimits {
        head_timeout: Duration::from_millis(400),
        keep_alive_timeout: Duration::from_millis(400),
        ..ConnLimits::default()
    })
    .await;
    // A head that trickles in never completes: the limit covers all of it.
    let (mut r, mut w) = TcpStream::connect(s.addr).await.unwrap().into_split();
    let trickle = tokio::spawn(async move {
        w.write_all(b"GET / HTTP/1.1\r\nX-Slow: ").await.unwrap();
        while w.write_all(b"a").await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let mut buf = Vec::new();
    let started = Instant::now();
    let _ = timeout(STUCK, r.read_to_end(&mut buf))
        .await
        .expect("a trickling request head keeps its connection");
    // By the limit set here, not by hyper's own 30 s.
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(buf.is_empty(), "{}", String::from_utf8_lossy(&buf));
    trickle.abort();
    // The limit does not cover the request itself, which takes longer.
    let mut c = TcpStream::connect(s.addr).await.unwrap();
    get_ok(&mut c, "/slow", "slow").await;
    // The connection is reused, then closed once idle for that long.
    get_ok(&mut c, "/", "hello").await;
    assert!(until_closed(&mut c).await.is_empty());
    let closed = |limit| s.metric(&format!("strata_net_timeouts_total{{limit=\"{limit}\"}}"));
    assert_eq!((closed("head"), closed("keep_alive")), (1, 1));
    assert_eq!(s.metric("strata_net_connections_total"), 2);
}

/// Each limit is short while the other cannot be reached.
#[tokio::test(flavor = "multi_thread")]
async fn idle_connections_and_late_heads_have_limits_of_their_own() {
    let short = Duration::from_secs(1);
    let s = toy(ConnLimits {
        head_timeout: STUCK,
        keep_alive_timeout: short,
        ..ConnLimits::default()
    })
    .await;
    // A new connection has the time of a head, not of an idle connection.
    let mut c = TcpStream::connect(s.addr).await.unwrap();
    tokio::time::sleep(2 * short).await;
    get_ok(&mut c, "/", "hello").await;
    // A head that began in time may take longer than the idle limit.
    c.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    tokio::time::sleep(2 * short).await;
    c.write_all(b"Host: x\r\n\r\n").await.unwrap();
    let mut buf = [0u8; 1024];
    let n = timeout(STUCK, c.read(&mut buf)).await.unwrap().unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 200"));
    // Then silence.
    let started = Instant::now();
    assert!(until_closed(&mut c).await.is_empty());
    assert!(started.elapsed() < STUCK / 2);

    let s = toy(ConnLimits {
        head_timeout: short,
        keep_alive_timeout: STUCK,
        ..ConnLimits::default()
    })
    .await;
    let mut c = TcpStream::connect(s.addr).await.unwrap();
    get_ok(&mut c, "/", "hello").await;
    // Idle for longer than a head may take.
    tokio::time::sleep(2 * short).await;
    get_ok(&mut c, "/", "hello").await;
    // Half a head.
    let started = Instant::now();
    c.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    assert!(until_closed(&mut c).await.is_empty());
    assert!(started.elapsed() < STUCK / 2);
    assert_eq!(s.metric("strata_net_timeouts_total{limit=\"head\"}"), 1);
}

/// While a client empties its receive buffer the server sees no progress,
/// here for about 5 s (measured on macOS), longer than the limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_but_steady_reader_gets_its_whole_response() {
    const PER_SECOND: usize = 64 * 1024;
    let s = toy(ConnLimits {
        write_stall_timeout: Duration::from_secs(3),
        ..ConnLimits::default()
    })
    .await;
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(64 * 1024).unwrap();
    let mut c = socket.connect(s.addr).await.unwrap();
    c.write_all(b"GET /big HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; PER_SECOND / 20];
    let mut got = 0;
    let started = Instant::now();
    loop {
        let n = timeout(STUCK, c.read(&mut buf)).await.unwrap().unwrap();
        if n == 0 {
            break;
        }
        got += n;
        let due = started + Duration::from_secs_f64(got as f64 / PER_SECOND as f64);
        tokio::time::sleep_until(due.into()).await;
    }
    assert!(got > BIG, "cut off after {got} of {BIG} bytes");
    assert_eq!(
        s.metric("strata_net_timeouts_total{limit=\"write_stall\"}"),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_reads_a_byte_now_and_then_is_cut_off() {
    let limit = Duration::from_millis(500);
    let app = Router::new().route("/huge", get(|| async { vec![b'x'; 64 << 20] }));
    let limits = ConnLimits {
        write_stall_timeout: limit,
        ..ConnLimits::default()
    };
    let s = serve(app, limits, Arc::default()).await;
    let mut c = TcpStream::connect(s.addr).await.unwrap();
    c.write_all(b"GET /huge HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let started = Instant::now();
    let mut byte = [0u8; 1];
    while s.metric("strata_net_timeouts_total{limit=\"write_stall\"}") == 0 {
        assert!(started.elapsed() < STUCK, "still served");
        timeout(STUCK, c.read(&mut byte)).await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started.elapsed() >= limit);
}

#[tokio::test(flavor = "multi_thread")]
async fn connections_beyond_the_cap_wait_for_a_free_one() {
    let s = toy(ConnLimits {
        max_connections: 2,
        ..ConnLimits::default()
    })
    .await;
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut c = TcpStream::connect(s.addr).await.unwrap();
        get_ok(&mut c, "/", "hello").await;
        held.push(c);
    }
    let addr = s.addr;
    let third = tokio::spawn(async move {
        let mut c = TcpStream::connect(addr).await.unwrap();
        get_ok(&mut c, "/", "hello").await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!third.is_finished(), "a third connection was served");
    held.pop();
    timeout(STUCK, third).await.unwrap().unwrap();
    // Twice if the free place was noticed before the third client took it.
    assert!((1..=2).contains(&s.metric("strata_net_connections_full_total")));
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_waits_for_requests_up_to_the_deadline() {
    let limits = ConnLimits {
        shutdown_timeout: Duration::from_secs(5),
        ..ConnLimits::default()
    };
    // Idle connections close at once and a request in progress is answered.
    let s = toy(limits.clone()).await;
    let mut idle = TcpStream::connect(s.addr).await.unwrap();
    get_ok(&mut idle, "/", "hello").await;
    let mut busy = TcpStream::connect(s.addr).await.unwrap();
    busy.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    s.stop.send(()).unwrap();
    let text = until_closed(&mut busy).await;
    assert!(text.ends_with(b"slow"));
    assert_eq!(timeout(STUCK, s.done).await.unwrap().unwrap(), 0);
    assert!(until_closed(&mut idle).await.is_empty());

    // One that never ends is cut off.
    let s = toy(ConnLimits {
        shutdown_timeout: Duration::from_millis(300),
        ..limits
    })
    .await;
    let mut c = TcpStream::connect(s.addr).await.unwrap();
    c.write_all(b"GET /never HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    s.stop.send(()).unwrap();
    let closed = timeout(STUCK, s.done)
        .await
        .expect("shutdown has no deadline")
        .unwrap();
    assert_eq!(closed, 1);
    assert!(until_closed(&mut c).await.is_empty());
}

/// A database server with one query slot and `system.query_log`.
struct Db {
    s: Serving,
    state: AppState,
    log: Arc<QueryLog>,
    token: String,
    ops: String,
    _dir: tempfile::TempDir,
}

const BODY_FILL: usize = 30;

async fn db(rows: usize, conn: ConnLimits) -> Db {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let mut mk = |p: &[Permission]| {
        store
            .create(
                TenantId::new("t").unwrap(),
                p.iter().copied().collect::<BTreeSet<_>>(),
                None,
                None,
            )
            .unwrap()
            .1
    };
    let token = mk(&[Permission::Ingest, Permission::Query]);
    let ops = mk(&[Permission::ClusterRead]);
    let data = dir.path().join("data");
    let mut o = EngineOptions::new(&data);
    o.wal.durability = Durability::Async;
    o.background = false;
    let log = Arc::new(
        QueryLog::open(
            &data,
            &o,
            &QueryLogConfig {
                flush_interval: Duration::from_millis(20),
                ..QueryLogConfig::default()
            },
        )
        .unwrap(),
    );
    let engine = Arc::new(Engine::open(o).unwrap());
    let state = AppState::new(
        engine,
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig {
            max_concurrent_queries: 1,
            max_query_rows: 1_000_000,
            conn: conn.clone(),
            ..ServerConfig::default()
        },
    )
    .with_query_log(Arc::clone(&log));
    let s = serve(router(state.clone()), conn, state.conn_stats()).await;
    let d = Db {
        s,
        state,
        log,
        token,
        ops,
        _dir: dir,
    };
    for start in (0..rows).step_by(5000) {
        let lines: String = (start..rows.min(start + 5000))
            .map(|i| format!("{{\"body\":\"{} {i}\"}}\n", "abcdefghij".repeat(BODY_FILL)))
            .collect();
        let (st, b) = d.call("POST", "/api/v1/ingest", &d.token, &lines).await;
        assert_eq!(st, 200, "{b}");
    }
    d
}

impl Db {
    /// Send a request without reading the response.
    async fn send(&self, method: &str, path: &str, token: &str, body: &str) -> TcpStream {
        let mut c = TcpStream::connect(self.s.addr).await.unwrap();
        let msg = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        c.write_all(msg.as_bytes()).await.unwrap();
        c
    }

    async fn call(&self, method: &str, path: &str, token: &str, body: &str) -> (u16, String) {
        let mut c = self.send(method, path, token, body).await;
        let text = String::from_utf8(until_closed(&mut c).await).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse().unwrap(), body.to_owned())
    }

    async fn start_query(&self, id: &str, sql: &str, stream: bool) -> TcpStream {
        let body = json!({"query": sql, "query_id": id, "stream": stream, "max_rows": 1_000_000,
                          "timeout_ms": 60_000});
        self.send("POST", "/api/v1/query", &self.token, &body.to_string())
            .await
    }

    /// The state of a query in the registry; `None` once it left.
    async fn state_of(&self, id: &str) -> Option<String> {
        let (st, b) = self
            .call("GET", &format!("/api/v1/query/{id}"), &self.token, "")
            .await;
        (st == 200).then(|| {
            serde_json::from_str::<Value>(&b).unwrap()["state"]
                .as_str()
                .unwrap()
                .to_owned()
        })
    }

    async fn wait_state(&self, id: &str, want: Option<&str>) {
        let started = Instant::now();
        loop {
            let now = self.state_of(id).await;
            if now.as_deref() == want {
                return;
            }
            assert!(
                started.elapsed() < STUCK,
                "query {id} is {now:?}, expected {want:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The statuses recorded for a query in `system.query_log`.
    async fn logged(&self, id: &str) -> Vec<String> {
        // A query is recorded when it ends, and written a little later.
        let c = self.log.counters();
        let written = async {
            self.state.queries_finished().await;
            while c.written.load(Ordering::Relaxed) < c.recorded.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        timeout(STUCK, written).await.unwrap();
        let sql = format!(
            "SELECT attributes['status'] AS s FROM system.query_log WHERE event_id = '{id}'"
        );
        let (st, b) = self
            .call(
                "POST",
                "/api/v1/query",
                &self.token,
                &json!({"query": sql}).to_string(),
            )
            .await;
        assert_eq!(st, 200, "{b}");
        serde_json::from_str::<Value>(&b).unwrap()["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["s"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn cancelled_metric(&self) -> String {
        let (st, b) = self.call("GET", "/api/v1/metrics", &self.ops, "").await;
        assert_eq!(st, 200);
        b.lines()
            .find_map(|l| l.strip_prefix("stratadb_queries_total{outcome=\"cancelled\"} "))
            .unwrap()
            .to_owned()
    }
}

/// Slow in every build: tries every pattern on each body and matches nothing.
const HEAVY: &str = "SELECT count(*) AS n FROM logs WHERE body LIKE '%a%b%c%d%e%f%g%h%i%z%' \
     OR body LIKE '%b%c%d%e%f%g%h%i%j%z%' OR body LIKE '%c%d%e%f%g%h%i%j%a%z%' \
     OR body LIKE '%d%e%f%g%h%i%j%a%b%z%' OR body LIKE '%e%f%g%h%i%j%a%b%c%z%'";

/// More than the block queue and the socket buffers hold.
const MANY_ROWS: usize = 120_000;

#[tokio::test(flavor = "multi_thread")]
async fn a_disconnected_client_cancels_its_query_which_is_still_recorded() {
    let d = db(MANY_ROWS, ConnLimits::default()).await;
    // Running.
    let c = d.start_query("ran", HEAVY, false).await;
    d.wait_state("ran", Some("running")).await;
    // Waiting for the only slot.
    let w = d
        .start_query("waited", "SELECT count(*) FROM logs", false)
        .await;
    d.wait_state("waited", Some("queued")).await;
    let ended = timeout(Duration::from_millis(50), d.state.queries_finished()).await;
    assert!(ended.is_err(), "two queries are open");
    drop(w);
    d.wait_state("waited", None).await;
    assert_eq!(d.state_of("ran").await.as_deref(), Some("running"));
    drop(c);
    d.wait_state("ran", None).await;
    timeout(STUCK, d.state.queries_finished()).await.unwrap();
    assert_eq!(d.logged("ran").await, ["cancelled"]);
    assert_eq!(d.logged("waited").await, ["cancelled"]);
    assert_eq!(d.cancelled_metric().await, "2");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_stops_reading_is_cut_off() {
    let stall = Duration::from_secs(1);
    let d = db(
        MANY_ROWS,
        ConnLimits {
            write_stall_timeout: stall,
            ..ConnLimits::default()
        },
    )
    .await;
    let started = Instant::now();
    let mut c = d
        .start_query("stalled", "SELECT body FROM logs", true)
        .await;
    d.wait_state("stalled", Some("running")).await;
    // Reads nothing: the worker waits for the client, holding the only slot.
    d.wait_state("stalled", None).await;
    assert!(started.elapsed() >= stall, "{:?}", started.elapsed());
    assert_eq!(d.logged("stalled").await, ["cancelled"]);
    // The connection is closed, with the response cut short.
    let got = until_closed(&mut c).await;
    assert!(got.starts_with(b"HTTP/1.1 200") && !got.ends_with(b"0\r\n\r\n"));
}

/// Without a connection, so that only the limit on the wait for one result
/// block can end the query: a client may take data all the time, and still
/// not a whole block.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_too_slow_for_one_block_frees_the_worker() {
    // The limit is the query timeout, or this if it is longer.
    let conn = ConnLimits {
        write_stall_timeout: Duration::from_secs(1),
        ..ConnLimits::default()
    };
    let d = db(MANY_ROWS, conn).await;
    let app = TowerToHyperService::new(router(d.state.clone()));
    // Long enough to fill the block queue: only then does the worker wait.
    let body = json!({"query": "SELECT body FROM logs", "query_id": "slow", "stream": true,
                      "max_rows": 1_000_000, "timeout_ms": 20_000});
    let request = axum::http::Request::post("/api/v1/query")
        .header("authorization", format!("Bearer {}", d.token))
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = app.call(request).await.unwrap();
    assert_eq!(response.status(), 200);
    d.wait_state("slow", None).await;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let end = String::from_utf8_lossy(&body[body.len().saturating_sub(300)..]);
    assert!(
        end.contains("the client took no result block within 20s")
            && end.contains("\"partial\":true"),
        "{end}"
    );
    timeout(STUCK, d.state.queries_finished()).await.unwrap();
    assert_eq!(d.logged("slow").await, ["timeout"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_past_its_deadline_cancels_and_records_queries() {
    let d = db(
        MANY_ROWS,
        ConnLimits {
            shutdown_timeout: Duration::from_millis(200),
            ..ConnLimits::default()
        },
    )
    .await;
    let _c = d.start_query("last", HEAVY, false).await;
    d.wait_state("last", Some("running")).await;
    let started = Instant::now();
    d.s.stop.send(()).unwrap();
    assert_eq!(timeout(STUCK, d.s.done).await.unwrap().unwrap(), 1);
    timeout(STUCK, d.state.queries_finished()).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    // A second listener on the same state reads the log.
    let d = Db {
        s: serve(
            router(d.state.clone()),
            ConnLimits::default(),
            Arc::default(),
        )
        .await,
        ..d
    };
    assert_eq!(d.logged("last").await, ["cancelled"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_does_not_arrive_is_refused() {
    let d = db(
        0,
        ConnLimits {
            body_timeout: Duration::from_millis(300),
            ..ConnLimits::default()
        },
    )
    .await;
    // OTLP exporters repeat a 503, but not a 408 (ADR-0073).
    for (path, status) in [
        ("/api/v1/ingest", "408"),
        ("/api/v1/query", "408"),
        ("/v1/logs", "503"),
    ] {
        let mut c = TcpStream::connect(d.s.addr).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{",
            d.token
        );
        c.write_all(head.as_bytes()).await.unwrap();
        let text = String::from_utf8(until_closed(&mut c).await).unwrap();
        assert!(
            text.starts_with(&format!("HTTP/1.1 {status}")),
            "{path}: {text}"
        );
        let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(
            body["message"].as_str().unwrap().contains("did not arrive"),
            "{path}: {body}"
        );
    }
    let (_, metrics) = d.call("GET", "/api/v1/metrics", &d.ops, "").await;
    assert!(
        metrics.contains("strata_net_timeouts_total{limit=\"body\"} 3\n"),
        "{metrics}"
    );
}

/// The real binary: SIGTERM with a connection that never finishes its
/// request ends within the configured deadline, and the memtable is flushed.
#[test]
fn the_server_process_stops_within_its_deadline_and_flushes() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    let dir = tempfile::tempdir().unwrap();
    let token = TokenStore::load(dir.path())
        .unwrap()
        .create(
            TenantId::new("t").unwrap(),
            BTreeSet::from([Permission::Ingest]),
            None,
            None,
        )
        .unwrap()
        .1;
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = dir.path().join("strata.toml");
    std::fs::write(
        &config,
        format!(
            "config_version = 1\ndata_dir = {:?}\nlisten = \"127.0.0.1:{port}\"\n[limits]\nshutdown_timeout_ms = 500\n[storage]\ndisk_reserve_bytes = 0\ndisk_reserve_ratio = 0.0\n",
            dir.path()
        ),
    )
    .unwrap();
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut server = Kill(
        std::process::Command::new(env!("CARGO_BIN_EXE_strata-server"))
            .args(["serve", "--config"])
            .arg(&config)
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    let connect = || loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(c) => return c,
            Err(e) => assert!(started.elapsed() < Duration::from_secs(60), "{e}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut c = connect();
    let body = r#"{"body":"kept"}"#;
    write!(
        c,
        "POST /api/v1/ingest HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut text = String::new();
    c.read_to_string(&mut text).unwrap();
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    let segments = || Engine::open(EngineOptions::new(dir.path())).map(|e| e.stats().segments);
    let mut open = connect();
    open.write_all(b"GET /api/v1/health HTTP/1.1\r\nX-Unfinished: ")
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let kill = std::process::Command::new("kill")
        .args(["-TERM", &server.0.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let stopping = Instant::now();
    let status = loop {
        if let Some(s) = server.0.try_wait().unwrap() {
            break s;
        }
        assert!(
            stopping.elapsed() < STUCK,
            "still running {STUCK:?} after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");
    assert_eq!(segments().unwrap(), 1, "the memtable was not flushed");
}
