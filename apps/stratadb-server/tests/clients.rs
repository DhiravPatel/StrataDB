//! What one client can take from the others (ADR-0068), over real sockets:
//! connections per client, requests refused before their body is received,
//! failed logins per client, and how the SDKs see a refusal.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use stratadb_common::TenantId;
use stratadb_server::audit::{verify, AuditLog};
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::net::{self, ClientListener, ConnLimits, Proxies};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Engine, EngineOptions};

/// Far longer than any limit set here: only a missing limit reaches it.
const STUCK: Duration = Duration::from_secs(60);

struct Srv {
    addr: SocketAddr,
    /// Every permission, on tenant `acme`.
    token: String,
    /// `query` alone.
    query_only: String,
    dir: tempfile::TempDir,
}

async fn start(cfg: ServerConfig) -> Srv {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let all = Permission::ALL.into_iter().collect::<BTreeSet<_>>();
    let tenant = TenantId::new("acme").unwrap();
    let token = store.create(tenant.clone(), all, None, None).unwrap().1;
    let query = BTreeSet::from([Permission::Query]);
    let query_only = store.create(tenant, query, None, None).unwrap().1;
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.background = false;
    let limits = cfg.conn.clone();
    let state = AppState::new(
        Arc::new(Engine::open(o).unwrap()),
        TokenStore::load(dir.path()).unwrap(),
        cfg,
    )
    .with_audit(AuditLog::open(dir.path()).unwrap());
    let stats = state.conn_stats();
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let clients = ClientListener::new(listener, &limits, Arc::clone(&stats));
        net::serve(clients, app, &limits, &stats, std::future::pending()).await
    });
    Srv {
        addr,
        token,
        query_only,
        dir,
    }
}

fn config(conn: ConnLimits) -> ServerConfig {
    ServerConfig {
        conn,
        ..ServerConfig::default()
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(STUCK)).unwrap();
    c.set_write_timeout(Some(STUCK)).unwrap();
    c
}

fn head(method: &str, path: &str, token: &str, extra: &str) -> String {
    format!("{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n{extra}\r\n")
}

/// Everything up to the end of the connection. A reset fails: it can take
/// data from the client that the server had sent before.
fn rest(c: &mut TcpStream) -> String {
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    out
}

/// One request on a connection of its own.
fn call(addr: SocketAddr, method: &str, path: &str, token: &str, extra: &str) -> String {
    let mut c = connect(addr);
    let extra = format!("Connection: close\r\n{extra}");
    c.write_all(head(method, path, token, &extra).as_bytes())
        .unwrap();
    rest(&mut c)
}

/// The value of a series in `/metrics`, asked for over `c`.
fn metric(c: &mut TcpStream, token: &str, series: &str) -> u64 {
    c.write_all(head("GET", "/api/v1/metrics", token, "").as_bytes())
        .unwrap();
    let mut text = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = c.read(&mut buf).unwrap();
        assert!(n > 0, "closed");
        text.extend_from_slice(&buf[..n]);
        let s = String::from_utf8_lossy(&text);
        let Some((h, body)) = s.split_once("\r\n\r\n") else {
            continue;
        };
        let length = h.lines().find_map(|l| l.strip_prefix("content-length: "));
        if body.len() == length.unwrap().parse::<usize>().unwrap() {
            return body
                .lines()
                .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
                .unwrap_or_else(|| panic!("no {series}"))
                .parse()
                .unwrap();
        }
    }
}

const REFUSED: &str = "strata_net_connections_refused_total{reason=\"client_connections\"}";

#[tokio::test(flavor = "multi_thread")]
async fn a_client_over_its_connection_limit_is_closed_at_once() {
    let limits = ConnLimits {
        max_connections: 20,
        max_connections_per_client: Some(2),
        exempt_loopback: false,
        ..ConnLimits::default()
    };
    let s = start(config(limits.clone())).await;
    let (mut a, mut b) = (connect(s.addr), connect(s.addr));
    let open = "strata_net_connections";
    assert!(metric(&mut a, &s.token, open) >= 1);
    assert_eq!(metric(&mut b, &s.token, open), 2);
    // Not left waiting, although there are free connections.
    for _ in 0..5 {
        let mut c = connect(s.addr);
        match c.read(&mut [0u8; 1]) {
            Ok(0) => {}
            Err(e) if e.kind() == ErrorKind::ConnectionReset => {}
            n => panic!("not closed: {n:?}"),
        }
    }
    assert_eq!(metric(&mut a, &s.token, REFUSED), 5);
    // Another address is not affected. macOS has only one without setup.
    let other = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    if other
        .bind(&SocketAddr::from(([127, 0, 0, 2], 0)).into())
        .is_ok()
    {
        other.connect(&s.addr.into()).unwrap();
        let mut c: TcpStream = other.into();
        assert_eq!(metric(&mut c, &s.token, open), 3);
    }
    // A closed connection makes room.
    drop(b);
    let started = Instant::now();
    while metric(&mut a, &s.token, open) != 1 {
        assert!(started.elapsed() < STUCK);
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut c = connect(s.addr);
    assert_eq!(metric(&mut c, &s.token, open), 2);

    // Loopback, and a proxy with any address, stand for many users.
    let proxy = Proxies::parse(&["127.0.0.0/8"]).unwrap();
    for (exempt_loopback, trusted_proxies) in [(true, Proxies::default()), (false, proxy)] {
        let s = start(config(ConnLimits {
            exempt_loopback,
            trusted_proxies,
            ..limits.clone()
        }))
        .await;
        let mut held: Vec<_> = (0..10).map(|_| connect(s.addr)).collect();
        for c in &mut held {
            assert_eq!(metric(c, &s.token, REFUSED), 0);
        }
    }
}

/// Every endpoint with a body, and one that ignores it.
const WITH_BODY: [(&str, &str); 7] = [
    ("POST", "/api/v1/ingest"),
    ("POST", "/api/v1/query"),
    ("POST", "/v1/logs"),
    ("POST", "/api/v1/admin/backup"),
    ("PUT", "/api/v1/retention"),
    ("PUT", "/api/v1/admin/compaction/throttle"),
    ("POST", "/api/v1/admin/compaction"),
];

#[tokio::test(flavor = "multi_thread")]
async fn bad_credentials_are_refused_without_the_body() {
    let s = start(ServerConfig {
        auth_failures_per_client_per_sec: 1000,
        ..ServerConfig::default()
    })
    .await;
    for (method, path) in WITH_BODY {
        // The client has sent little of its body and waits.
        let mut c = connect(s.addr);
        let h = head(method, path, "sdb_bad", "Content-Length: 1000000\r\n");
        c.write_all(format!("{h}{{").as_bytes()).unwrap();
        let started = Instant::now();
        let got = rest(&mut c);
        assert!(got.starts_with("HTTP/1.1 401 "), "{method} {path}: {got}");
        assert!(got.contains("\r\nconnection: close\r\n"), "{got}");
        assert!(got.contains("unauthenticated"), "{got}");
        assert!(started.elapsed() < STUCK / 2);

        // One that asks first is not told to continue.
        let expect = "Expect: 100-continue\r\nContent-Length: 1000000\r\n";
        let mut c = connect(s.addr);
        c.write_all(head(method, path, "sdb_bad", expect).as_bytes())
            .unwrap();
        let got = rest(&mut c);
        assert!(got.starts_with("HTTP/1.1 401 "), "{method} {path}: {got}");
    }
    // Without a body to skip, the connection stays usable.
    let mut c = connect(s.addr);
    c.write_all(head("GET", "/api/v1/whoami", "sdb_bad", "").as_bytes())
        .unwrap();
    let mut buf = [0u8; 1024];
    let n = c.read(&mut buf).unwrap();
    let got = String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(got.starts_with("HTTP/1.1 401 ") && !got.contains("connection: close"));
    assert_eq!(
        metric(
            &mut c,
            &s.token,
            "strata_net_timeouts_total{limit=\"body\"}"
        ),
        0
    );

    // With good credentials it is told to continue, and its body is read.
    let body = r#"{"body":"asked first"}"#;
    let extra = format!(
        "Connection: close\r\nExpect: 100-continue\r\nContent-Length: {}\r\n",
        body.len()
    );
    let mut c = connect(s.addr);
    c.write_all(head("POST", "/api/v1/ingest", &s.token, &extra).as_bytes())
        .unwrap();
    let mut buf = [0u8; 1024];
    let n = c.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"HTTP/1.1 100 Continue\r\n\r\n");
    c.write_all(body.as_bytes()).unwrap();
    let got = rest(&mut c);
    assert!(
        got.starts_with("HTTP/1.1 200 ") && got.contains(r#""accepted":1"#),
        "{got}"
    );
}

/// Most clients send their whole request before they look at the answer.
/// They must find it, not a connection reset by data nobody read.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_still_sending_gets_its_refusal() {
    let s = start(config(ConnLimits::default())).await;
    let body = vec![b'x'; 20 << 20];
    let length = format!("Content-Length: {}\r\n", body.len());
    for (token, want) in [("sdb_bad", "HTTP/1.1 401 "), (&s.token, "HTTP/1.1 413 ")] {
        let mut c = connect(s.addr);
        c.write_all(head("POST", "/api/v1/ingest", token, &length).as_bytes())
            .unwrap();
        // Slow enough that the answer is out long before the end.
        for part in body.chunks(1 << 20) {
            c.write_all(part).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        let got = rest(&mut c);
        assert!(got.starts_with(want), "{got}");
        assert!(got.contains("\r\nconnection: close\r\n"), "{got}");
        // The server waits for more (up to 10 s) only as long as the client
        // is there.
        drop(c);
        let started = Instant::now();
        let mut c = connect(s.addr);
        while metric(&mut c, &s.token, "strata_net_connections") > 1 {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_revoked_while_the_body_arrives_is_refused() {
    let s = start(ServerConfig {
        token_reload_interval: Duration::from_millis(100),
        ..ServerConfig::default()
    })
    .await;
    let body = r#"{"body":"too late"}"#;
    let extra = format!("Connection: close\r\nContent-Length: {}\r\n", body.len());
    let mut c = connect(s.addr);
    let h = head("POST", "/api/v1/ingest", &s.token, &extra);
    c.write_all(format!("{h}{}", &body[..5]).as_bytes())
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let id = s.token.split('_').nth(1).unwrap();
    TokenStore::load(s.dir.path()).unwrap().revoke(id).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    c.write_all(&body.as_bytes()[5..]).unwrap();
    let got = rest(&mut c);
    assert!(got.starts_with("HTTP/1.1 401 "), "{got}");
}

/// The token file is looked at once per `token_reload_interval`, so the check
/// before the body can be that old already. A body that takes less than the
/// interval must not add its own time.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_does_not_prolong_the_use_of_a_revoked_token() {
    let s = start(ServerConfig {
        token_reload_interval: Duration::from_secs(3),
        ..ServerConfig::default()
    })
    .await;
    let started = Instant::now();
    let id = s.token.split('_').nth(1).unwrap();
    TokenStore::load(s.dir.path()).unwrap().revoke(id).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let body = r#"{"body":"too late"}"#;
    let extra = format!("Connection: close\r\nContent-Length: {}\r\n", body.len());
    let mut c = connect(s.addr);
    let h = head("POST", "/api/v1/ingest", &s.token, &extra);
    c.write_all(format!("{h}{}", &body[..5]).as_bytes())
        .unwrap();
    while started.elapsed() <= Duration::from_millis(3100) {
        std::thread::sleep(Duration::from_millis(20));
    }
    c.write_all(&body.as_bytes()[5..]).unwrap();
    let got = rest(&mut c);
    assert!(got.starts_with("HTTP/1.1 401 "), "{got}");
}

/// The server waits for a refused client that is still sending, but not for
/// ever: the connection, and the client's place in the limits, come back.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_client_that_stays_is_dropped() {
    let s = start(ServerConfig::default()).await;
    let mut silent = connect(s.addr);
    let length = "Content-Length: 1000000\r\n";
    silent
        .write_all(head("POST", "/api/v1/ingest", "sdb_bad", length).as_bytes())
        .unwrap();
    assert!(rest(&mut silent).starts_with("HTTP/1.1 401 "));
    let mut c = connect(s.addr);
    let started = Instant::now();
    while metric(&mut c, &s.token, "strata_net_connections") > 1 {
        assert!(started.elapsed() < STUCK, "still held");
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(silent);
}

fn records(dir: &Path, event: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(AuditLog::path_for(dir)).unwrap_or_default();
    // A line being appended has no newline yet.
    text.split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["record"].clone())
        .filter(|r| r["event"] == event)
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_logins_are_limited_and_counted_per_client() {
    const PER_CLIENT: u32 = 3;
    let s = start(ServerConfig {
        auth_failures_per_client_per_sec: PER_CLIENT,
        ..config(ConnLimits {
            trusted_proxies: Proxies::parse(&["127.0.0.1"]).unwrap(),
            ..ConnLimits::default()
        })
    })
    .await;
    let from = |client: &str| format!("X-Forwarded-For: 198.18.0.9, {client}\r\n");
    // One client guesses as fast as it can, over one connection.
    const N: usize = 400;
    let mut c = connect(s.addr);
    let one = |extra: &str| head("GET", "/api/v1/whoami", "sdb_bad", extra);
    let mut guesses = one(&from("203.0.113.5")).repeat(N - 1);
    guesses.push_str(&one(&format!(
        "Connection: close\r\n{}",
        from("203.0.113.5")
    )));
    let started = Instant::now();
    c.write_all(guesses.as_bytes()).unwrap();
    // Others get the clear answer meanwhile, and good tokens work, also
    // from the same address.
    for other in ["203.0.113.6", "2001:db8:1:2::7"] {
        let got = call(s.addr, "GET", "/api/v1/whoami", "sdb_bad", &from(other));
        assert!(got.starts_with("HTTP/1.1 401 "), "{got}");
    }
    let got = call(
        s.addr,
        "GET",
        "/api/v1/whoami",
        &s.token,
        &from("203.0.113.5"),
    );
    assert!(got.starts_with("HTTP/1.1 200 "), "{got}");
    let got = rest(&mut c);
    let clear = got.matches("HTTP/1.1 401 ").count();
    let limited = got.matches("HTTP/1.1 429 ").count();
    assert_eq!(clear + limited, N);
    // Its own limit applies in every second that it took.
    let windows = started.elapsed().as_secs() as usize + 2;
    let most = windows * PER_CLIENT as usize;
    assert!(
        (PER_CLIENT as usize..=most).contains(&clear),
        "{clear} of at most {most}"
    );
    assert!(limited > 0);

    // The log accounts for every attempt of every client.
    let dir = s.dir.path();
    let by_client = |ip: &str| {
        let own = records(dir, "auth_failure");
        let own = own.iter().filter(|r| r["details"]["client"] == ip).count();
        let mut counted = 0;
        for r in records(dir, "auth_failure_suppressed") {
            assert_eq!(r["details"]["other_clients_count"], 0);
            for c in r["details"]["clients"].as_array().unwrap() {
                if c["client"] == ip {
                    counted += c["count"].as_u64().unwrap() as usize;
                }
            }
        }
        (own, counted)
    };
    let started = Instant::now();
    while by_client("203.0.113.5").0 + by_client("203.0.113.5").1 < N {
        assert!(started.elapsed() < STUCK, "{:?}", by_client("203.0.113.5"));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(by_client("203.0.113.5"), (clear, limited));
    assert_eq!(by_client("203.0.113.6"), (1, 0));
    assert_eq!(by_client("2001:db8:1:2::7"), (1, 0));
    // What the client wrote into the header itself is not believed.
    assert_eq!(by_client("198.18.0.9"), (0, 0));
    verify(dir).unwrap();
    let mut c = connect(s.addr);
    assert_eq!(
        metric(
            &mut c,
            &s.token,
            "strata_auth_failures_total{status=\"429\"}"
        ),
        limited as u64
    );

    // A peer that is no proxy cannot name another client.
    let s = start(config(ConnLimits::default())).await;
    call(
        s.addr,
        "GET",
        "/api/v1/whoami",
        "sdb_bad",
        &from("203.0.113.5"),
    );
    let started = Instant::now();
    while records(s.dir.path(), "auth_failure").is_empty() {
        assert!(started.elapsed() < STUCK);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let r = &records(s.dir.path(), "auth_failure")[0];
    assert_eq!(r["details"]["client"], "127.0.0.1");
}

/// Runs an SDK's `refused` check against a server: a bad token with a large
/// batch must surface as the 401 after one attempt, and a connection closed
/// by the limit per client must be retried until there is room.
/// A query runs in a task of its own, and may find there that a permission is
/// missing (system tables, ADR-0067): the record names the client all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_system_table_is_audited_with_the_client() {
    let s = start(config(ConnLimits {
        trusted_proxies: Proxies::parse(&["127.0.0.1"]).unwrap(),
        ..ConnLimits::default()
    }))
    .await;
    let from = "X-Forwarded-For: 203.0.113.5\r\n";
    let got = call(s.addr, "GET", "/api/v1/metrics", &s.query_only, from);
    assert!(got.starts_with("HTTP/1.1 403 "), "{got}");
    let body = r#"{"query":"SELECT * FROM system.metrics"}"#;
    let extra = format!(
        "Connection: close\r\nContent-Length: {}\r\n{from}",
        body.len()
    );
    let mut c = connect(s.addr);
    let msg = head("POST", "/api/v1/query", &s.query_only, &extra) + body;
    c.write_all(msg.as_bytes()).unwrap();
    let got = rest(&mut c);
    assert!(got.starts_with("HTTP/1.1 403 "), "{got}");
    let started = Instant::now();
    let denied = loop {
        let r = records(s.dir.path(), "permission_denied");
        if r.len() == 2 {
            break r;
        }
        assert!(started.elapsed() < STUCK, "{r:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let want = serde_json::json!({"permission": "cluster.read", "client": "203.0.113.5"});
    for r in denied {
        assert_eq!(r["details"], want);
    }
}

async fn sdk(program: &str, args: &[&str], dir: &str, env: &[(&str, &str)]) {
    let mut cmd = std::process::Command::new(program);
    if cmd.arg("--help").output().is_err() {
        eprintln!("{program} not found; skipping");
        return;
    }
    let s = start(config(ConnLimits {
        max_connections_per_client: Some(1),
        exempt_loopback: false,
        ..ConnLimits::default()
    }))
    .await;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .current_dir(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../sdk")
                .join(dir),
        )
        .env("STRATADB_REFUSED_URL", format!("http://{}", s.addr))
        .env("STRATADB_TOKEN", &s.token)
        .envs(env.iter().copied());
    let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
        .await
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && log.contains("refused: ok"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_python_sdk_understands_refusals() {
    let env = [("PYTHONPATH", ".")];
    sdk("python3", &["-B", "tests/refused.py"], "python", &env).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_go_sdk_understands_refusals() {
    let args = ["test", "-count=1", "-v", "-run", "TestRefusals", "."];
    sdk("go", &args, "go", &[]).await;
}
