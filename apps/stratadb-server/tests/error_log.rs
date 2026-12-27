//! The server's log for failed requests, over HTTP: a storage error is logged
//! once, with the details the client is not told; errors of the client are
//! only in the access log. No line has query text, literals or a token.
//! (One test: it reads the log of its whole process.)

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use stratadb_common::TenantId;
use stratadb_server::audit::AuditLog;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Srv {
    addr: std::net::SocketAddr,
    log: Log,
}

impl Srv {
    /// (status, body, the lines logged for the request)
    async fn post(&self, token: &str, path: &str, body: &str) -> (u16, String, Vec<Value>) {
        self.log.0.lock().unwrap().clear();
        let mut c = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        let msg = format!(
            "POST {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        c.write_all(msg.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        c.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).into_owned();
        let logged = String::from_utf8(self.log.0.lock().unwrap().clone()).unwrap();
        for hidden in [token, "Bearer", "needle", "SELECT", "select"] {
            assert!(!logged.contains(hidden), "{hidden} is in the log: {logged}");
        }
        (
            text[9..12].parse().unwrap(),
            text.split_once("\r\n\r\n").unwrap().1.to_owned(),
            logged
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect(),
        )
    }

    async fn query(&self, token: &str, sql: &str, stream: bool) -> (u16, String, Vec<Value>) {
        // A small batch query scans on one thread, segment after segment.
        let body = json!({
            "query": sql, "stream": stream, "max_rows": 100_000, "workload_class": "batch",
        })
        .to_string();
        self.post(token, "/api/v1/query", &body).await
    }
}

fn errors(lines: &[Value]) -> Vec<&Value> {
    lines.iter().filter(|l| l["level"] == "ERROR").collect()
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(d) = dirs.pop() {
        for f in std::fs::read_dir(d).unwrap() {
            let p = f.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "sseg") {
                found.push(p);
            }
        }
    }
    found
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_request_is_logged_once_without_its_text() {
    let log = Log::default();
    let to = log.clone();
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || to.clone())
        .init();
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let mut token = |p: &[Permission]| {
        let p = p.iter().copied().collect::<BTreeSet<_>>();
        store
            .create(TenantId::new("t").unwrap(), p, None, None)
            .unwrap()
            .1
    };
    let rw = token(&[Permission::Ingest, Permission::Query]);
    let w = token(&[Permission::Ingest]);
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.wal.durability = Durability::Async;
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let cfg = ServerConfig {
        max_query_rows: 1_000_000,
        ..ServerConfig::default()
    };
    let store = TokenStore::load(dir.path()).unwrap();
    let app = router(AppState::new(Arc::clone(&engine), store, cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = Srv { addr, log };

    for from in (0..30_000).step_by(2000) {
        let events: Vec<Value> = (from..from + 2000)
            .map(|i| json!({"body": format!("needle {i}"), "service": format!("svc-{}", i % 7)}))
            .collect();
        let (st, b, lines) = s
            .post(&rw, "/api/v1/ingest", &Value::from(events).to_string())
            .await;
        assert_eq!((st, errors(&lines).len()), (200, 0), "{b}");
        if from == 14_000 {
            engine.flush().unwrap();
        }
    }
    engine.flush().unwrap();

    // The client's own errors: the access line is all there is.
    for (tok, sql, want) in [
        (&rw, "SELECT nope FROM logs WHERE body = 'needle'", 400),
        (&rw, "SELECT ' FROM needle", 400),
        (
            &rw,
            "SELECT body FROM logs WHERE body = 'needle' LIMIT 1 OFFSET 9999999999999999999999",
            400,
        ),
        (&w, "SELECT body FROM logs WHERE body = 'needle'", 403),
        (&"no-such-token".to_owned(), "SELECT body FROM logs", 401),
    ] {
        let (st, b, lines) = s.query(tok, sql, false).await;
        assert_eq!(st, want, "{b}");
        assert!(errors(&lines).is_empty(), "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l["target"] == "access" && l["status"] == want),
            "{lines:?}"
        );
    }

    // The second of two segments is damaged: that is found after rows of the
    // first were sent, or, when no rows are streamed, before any is.
    let mut files = segments(dir.path());
    files.sort();
    assert_eq!(files.len(), 2);
    let file = files.pop().unwrap();
    let clean = std::fs::read(&file).unwrap();
    let (mut whole, mut streamed) = (0, 0);
    for step in 1..20 {
        let mut bytes = clean.clone();
        let at = bytes.len() * step / 20;
        bytes[at] ^= 0x04;
        std::fs::write(&file, bytes).unwrap();
        for stream in [false, true] {
            let sql = "SELECT body FROM logs WHERE service != 'needle'";
            let (st, b, lines) = s.query(&rw, sql, stream).await;
            let partial = b.contains("\"partial\":true");
            let failed = st != 200 || partial;
            let found = errors(&lines);
            assert_eq!(found.len(), usize::from(failed), "{st} {lines:?}");
            if failed {
                assert_eq!(found[0]["kind"], "corruption", "{lines:?}");
                assert_eq!(found[0]["component"], "server");
                assert!(!found[0]["detail"].as_str().unwrap().is_empty());
                assert!(b.contains("see server logs"));
                assert!(!b.contains("sseg") && !b.contains("checksum"));
                assert!(partial != (st == 500), "{st}");
            }
            streamed += usize::from(partial);
            whole += usize::from(st == 500);
        }
    }
    std::fs::write(&file, clean).unwrap();
    assert!(
        whole > 0 && streamed > 0,
        "{whole} whole, {streamed} streamed"
    );

    // Actions of an administrator: a backup that fails on the disk, and one
    // that is not made because the audit record cannot be written.
    let etc = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(etc.path()).unwrap();
    let all = Permission::ALL.into_iter().collect::<BTreeSet<_>>();
    let admin = store.create(TenantId::new("t").unwrap(), all, None, None);
    let admin = admin.unwrap().1;
    let root = etc.path().join("backups");
    std::fs::write(&root, "not a directory").unwrap();
    for audited in [false, true] {
        let cfg = ServerConfig {
            backup_root: Some(root.clone()),
            ..ServerConfig::default()
        };
        let store = TokenStore::load(etc.path()).unwrap();
        let mut state = AppState::new(Arc::clone(&engine), store, cfg);
        if audited {
            state = state.with_audit(AuditLog::open(etc.path()).unwrap());
            std::fs::create_dir(AuditLog::path_for(etc.path())).unwrap();
        }
        let app = router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let log = s.log.clone();
        let s = Srv { addr, log };
        let body = r#"{"name": "b1"}"#;
        let (st, b, lines) = s.post(&admin, "/api/v1/admin/backup", body).await;
        assert_eq!(st, if audited { 503 } else { 500 }, "{b}");
        assert!(!b.contains(etc.path().to_str().unwrap()), "{b}");
        let ours =
            |l: &&Value| l["target"] != "access" && (l["level"] == "ERROR" || l["level"] == "WARN");
        let found: Vec<_> = lines.iter().filter(ours).collect();
        assert_eq!(found.len(), 1, "{lines:?}");
        let component = if audited { "audit" } else { "server" };
        assert_eq!(found[0]["component"], component);
        assert_eq!(found[0]["level"], "ERROR");
    }
}
