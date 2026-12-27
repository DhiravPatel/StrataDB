//! Failed logins and the audit log (ADR-0022): the limiter bounds what an
//! unauthenticated client can make the server write, nothing is lost, no
//! request waits for the disk, and administrative actions fail closed.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::Value;
use stratadb_common::TenantId;
use stratadb_server::audit::{verify, AuditLog};
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::net::{self, ClientListener};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const WAIT: Duration = Duration::from_secs(20);

struct Srv {
    addr: std::net::SocketAddr,
    /// `query` on tenant `acme`.
    reader: String,
    /// Every administrative permission.
    admin: String,
    dir: tempfile::TempDir,
}

fn token(dir: &Path, perms: &[Permission]) -> String {
    TokenStore::load(dir)
        .unwrap()
        .create(
            TenantId::new("acme").unwrap(),
            perms.iter().copied().collect::<BTreeSet<_>>(),
            None,
            None,
        )
        .unwrap()
        .1
}

async fn start(auth_failures_per_client_per_sec: u32) -> Srv {
    let dir = tempfile::tempdir().unwrap();
    let reader = token(dir.path(), &[Permission::Query]);
    let admin = token(
        dir.path(),
        &[
            Permission::ClusterAdmin,
            Permission::ClusterRead,
            Permission::BackupCreate,
            Permission::RetentionManage,
        ],
    );
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.background = false;
    let cfg = ServerConfig {
        auth_failures_per_client_per_sec,
        backup_root: Some(dir.path().join("backups")),
        ..ServerConfig::default()
    };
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
        reader,
        admin,
        dir,
    }
}

fn request(method: &str, path: &str, token: &str, body: &str, connection: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: {connection}\r\n\
         Authorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

async fn req(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    token: &str,
    body: &str,
) -> (u16, String) {
    let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
    c.write_all(request(method, path, token, body, "close").as_bytes())
        .await
        .unwrap();
    let mut buf = String::new();
    c.read_to_string(&mut buf).await.unwrap();
    let body = buf.split_once("\r\n\r\n").unwrap().1.to_owned();
    (buf[9..12].parse().unwrap(), body)
}

/// `n` equal requests on one connection, sent at once: the statuses.
fn pipelined(n: usize, path: &str, token: &str) -> String {
    let mut out = request("GET", path, token, "", "keep-alive").repeat(n - 1);
    out.push_str(&request("GET", path, token, "", "close"));
    out
}

fn count(responses: &str, status: u16) -> u64 {
    responses.matches(&format!("HTTP/1.1 {status} ")).count() as u64
}

fn records(dir: &Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(AuditLog::path_for(dir)) else {
        return Vec::new();
    };
    // A line being appended has no newline yet.
    text.split_inclusive('\n')
        .filter(|l| l.ends_with('\n'))
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["record"].clone())
        .collect()
}

/// Records of `event`, and the events counted in its summary records.
fn tally(dir: &Path, event: &str) -> (u64, u64) {
    let r = records(dir);
    let own = r.iter().filter(|r| r["event"] == event).count() as u64;
    let summary = format!("{event}_suppressed");
    let counted = r
        .iter()
        .filter(|r| r["event"] == summary.as_str())
        .map(|r| r["details"]["count"].as_u64().unwrap())
        .sum();
    (own, counted)
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ok() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn burst(s: &Srv, n: usize, path: &str, token: &str) -> String {
    let mut c = tokio::net::TcpStream::connect(s.addr).await.unwrap();
    c.write_all(pipelined(n, path, token).as_bytes())
        .await
        .unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_logins_over_the_limit_are_counted_in_one_record() {
    const N: u64 = 300;
    let s = start(5).await;
    let dir = s.dir.path();
    let started = Instant::now();
    let out = burst(&s, N as usize, "/api/v1/whoami", "sdb_bogus_token").await;
    let windows = started.elapsed().as_secs() + 2;
    let (refused, limited) = (count(&out, 401), count(&out, 429));
    assert_eq!(refused + limited, N);
    assert!(limited > 0, "{refused} within the limit");
    // The summary follows by itself, without another request.
    wait_for("every failure is accounted for", || {
        let (own, counted) = tally(dir, "auth_failure");
        own + counted == N
    })
    .await;
    // Exactly the failures within the limit have their own record.
    assert_eq!(tally(dir, "auth_failure"), (refused, limited));
    let r = records(dir);
    let summaries: Vec<_> = r
        .iter()
        .filter(|r| r["event"] == "auth_failure_suppressed")
        .collect();
    assert!(
        summaries.len() as u64 <= windows,
        "{} summaries in {windows} windows",
        summaries.len()
    );
    for x in ["from", "to"] {
        assert!(summaries[0]["details"][x].is_string(), "{}", summaries[0]);
    }
    for s in &summaries {
        assert_eq!(s["details"]["clients"][0]["client"], "127.0.0.1");
        assert_eq!(s["details"]["clients"][0]["count"], s["details"]["count"]);
        assert_eq!(s["details"]["other_clients_count"], 0);
    }
    assert_eq!(r[0]["details"]["client"], "127.0.0.1");
    assert_eq!(verify(dir).unwrap(), r.len() as u64);
    let log = std::fs::read_to_string(AuditLog::path_for(dir)).unwrap();
    assert!(!log.contains("bogus"), "a presented credential was logged");
    // Valid tokens are not affected by the limit.
    assert_eq!(
        req(s.addr, "GET", "/api/v1/whoami", &s.reader, "").await.0,
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_denials_keep_their_token_and_permission() {
    const N: u64 = 200;
    let s = start(5).await;
    let dir = s.dir.path();
    let out = burst(&s, N as usize, "/api/v1/metrics", &s.reader).await;
    // The limit applies to the records, not to the answer.
    assert_eq!(count(&out, 403), N);
    wait_for("every denial is accounted for", || {
        let (own, counted) = tally(dir, "permission_denied");
        own + counted == N
    })
    .await;
    let r = records(dir);
    assert!((r.len() as u64) < N, "{} records", r.len());
    let id = s.reader.split('_').nth(1).unwrap();
    for r in &r {
        assert_eq!(r["token_id"], id);
        assert_eq!(r["tenant"], "acme");
        assert_eq!(r["details"]["permission"], "cluster.read");
    }
    assert_eq!(verify(dir).unwrap(), r.len() as u64);
}

/// Another process holds the audit log's lock. The runtime has one thread,
/// so a handler that waited for it would stop the whole server.
#[tokio::test(flavor = "current_thread")]
async fn a_blocked_audit_log_does_not_block_the_network_threads() {
    let s = start(50).await;
    let path = AuditLog::path_for(s.dir.path());
    let (locked_tx, locked) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.lock().unwrap();
        locked_tx.send(()).unwrap();
        // Gives up in the end, so that a blocked server fails the test.
        released.recv_timeout(WAIT).is_ok()
    });
    locked.recv().unwrap();
    assert_eq!(
        req(s.addr, "GET", "/api/v1/whoami", "sdb_bad", "").await.0,
        401
    );
    assert_eq!(
        req(s.addr, "GET", "/api/v1/metrics", &s.reader, "").await.0,
        403
    );
    // An administrative action waits for its record; others are served.
    let (addr, admin) = (s.addr, s.admin.clone());
    let action =
        tokio::spawn(
            async move { req(addr, "POST", "/api/v1/admin/compaction", &admin, "").await },
        );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(req(s.addr, "GET", "/api/v1/health", "", "").await.0, 200);
    assert!(!action.is_finished());
    let _ = release.send(());
    assert_eq!(action.await.unwrap().0, 200);
    assert!(
        holder.join().unwrap(),
        "the server waited for the audit log"
    );
    // Durable before the action ran, after the events that preceded it.
    let events: Vec<_> = records(s.dir.path())
        .iter()
        .map(|r| r["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        events,
        ["auth_failure", "permission_denied", "admin_compaction"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_actions_fail_closed_and_events_survive_an_unwritable_log() {
    let s = start(50).await;
    let dir = s.dir.path();
    let path = AuditLog::path_for(dir);
    std::fs::create_dir(&path).unwrap(); // cannot be opened for writing
    let rate = req(
        s.addr,
        "GET",
        "/api/v1/admin/compaction/throttle",
        &s.admin,
        "",
    )
    .await;
    for (method, path, body) in [
        ("PUT", "/api/v1/retention", r#"{"max_age_days": 3}"#),
        ("DELETE", "/api/v1/retention", ""),
        ("POST", "/api/v1/admin/compaction", ""),
        ("POST", "/api/v1/admin/backup", r#"{"name": "b1"}"#),
        (
            "PUT",
            "/api/v1/admin/compaction/throttle",
            r#"{"max_write_bytes_per_sec": 0}"#,
        ),
    ] {
        let (status, body) = req(s.addr, method, path, &s.admin, body).await;
        assert_eq!(status, 503, "{method} {path}: {body}");
        assert!(body.contains("audit log unavailable"), "{body}");
    }
    let (_, policy) = req(s.addr, "GET", "/api/v1/retention", &s.admin, "").await;
    assert!(policy.contains(r#""policy":null"#), "{policy}");
    assert!(!dir.join("backups").join("b1").exists());
    assert_eq!(
        req(
            s.addr,
            "GET",
            "/api/v1/admin/compaction/throttle",
            &s.admin,
            ""
        )
        .await,
        rate
    );
    // Security events do not take the API down, and are kept.
    assert_eq!(
        req(s.addr, "GET", "/api/v1/whoami", "sdb_bad", "").await.0,
        401
    );
    assert_eq!(
        req(s.addr, "GET", "/api/v1/metrics", &s.reader, "").await.0,
        403
    );
    std::fs::remove_dir(&path).unwrap();
    wait_for("the events are written", || records(dir).len() == 2).await;
    assert_eq!(tally(dir, "auth_failure"), (1, 0));
    assert_eq!(tally(dir, "permission_denied"), (1, 0));
    let (status, _) = req(
        s.addr,
        "PUT",
        "/api/v1/retention",
        &s.admin,
        r#"{"max_age_days": 3}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(verify(dir).unwrap(), 3);
}

/// SIGTERM right after a burst: the count whose window is still open is
/// written before the server's last record.
#[test]
fn shutdown_writes_what_is_waiting() {
    struct Child(std::process::Child);
    impl Drop for Child {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    const N: usize = 300;
    let dir = tempfile::tempdir().unwrap();
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let mut server = Child(
        std::process::Command::new(env!("CARGO_BIN_EXE_strata-server"))
            .args(["serve", "--listen", &addr.to_string(), "--data-dir"])
            .arg(dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + 3 * WAIT;
    let mut c = loop {
        if let Ok(c) = std::net::TcpStream::connect(addr) {
            break c;
        }
        assert!(Instant::now() < deadline, "the server did not start");
        std::thread::sleep(Duration::from_millis(20));
    };
    c.write_all(pipelined(N, "/api/v1/whoami", "sdb_bad").as_bytes())
        .unwrap();
    let mut out = String::new();
    c.read_to_string(&mut out).unwrap();
    assert!(std::process::Command::new("kill")
        .args(["-TERM", &server.0.id().to_string()])
        .status()
        .unwrap()
        .success());
    assert!(server.0.wait().unwrap().success());
    let (refused, limited) = (count(&out, 401), count(&out, 429));
    assert!(limited > 0 && refused + limited == N as u64, "{refused}");
    assert_eq!(tally(dir.path(), "auth_failure"), (refused, limited));
    let r = records(dir.path());
    assert_eq!(r.last().unwrap()["event"], "server_stop");
    assert_eq!(verify(dir.path()).unwrap(), r.len() as u64);
}
