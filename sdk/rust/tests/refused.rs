//! What the client makes of a refusal: a bad token with a large batch, and a
//! connection closed by the server's limit per client (ADR-0068).

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use stratadb_client::{Client, ClientConfig, ClientError, MetricsHook};
use stratadb_common::TenantId;
use stratadb_server::auth::{Permission, TokenStore};
use stratadb_server::net::{self, ClientListener, ConnLimits};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Engine, EngineOptions};

struct Attempts(AtomicU32);

impl MetricsHook for Attempts {
    fn on_attempt(&self, _: &str, _: u32, _: Option<u16>, _: Duration) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// Hexadecimal digits without a pattern, so that they compress to half.
fn noise(mut seed: u64, len: usize) -> String {
    let mut s = String::with_capacity(len + 16);
    while s.len() < len {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        s.push_str(&format!("{:08x}", seed >> 32));
    }
    s
}

#[test]
fn refusals_are_understood() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = TokenStore::load(dir.path()).unwrap();
    let tenant = TenantId::new("sdk").unwrap();
    let ingest = BTreeSet::from([Permission::Ingest]);
    let token = store.create(tenant, ingest, None, None).unwrap().1;
    let mut o = EngineOptions::new(dir.path().join("data"));
    o.background = false;
    let state = AppState::new(
        Arc::new(Engine::open(o).unwrap()),
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    );
    let limits = ConnLimits {
        max_connections_per_client: Some(1),
        exempt_loopback: false,
        ..ConnLimits::default()
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let addr = rt.block_on(async {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            let stats = state.conn_stats();
            let l = ClientListener::new(l, &limits, Arc::clone(&stats));
            net::serve(l, router(state), &limits, &stats, std::future::pending()).await
        });
        addr
    });
    let url = format!("http://{addr}");

    // Several MB after compression: answered long before the server has them.
    let batch: Vec<_> = (0..1000).map(|i| json!({"body": noise(i, 8192)})).collect();
    let attempts = Arc::new(Attempts(AtomicU32::new(0)));
    let mut cfg = ClientConfig::new(&url, "sdb_bad");
    cfg.metrics = Some(attempts.clone());
    let e = Client::new(cfg).unwrap().ingest(&batch).unwrap_err();
    assert!(
        matches!(&e, ClientError::Server { status: 401, kind, .. } if kind == "unauthenticated"),
        "{e}"
    );
    assert_eq!(attempts.0.load(Ordering::Relaxed), 1);

    // The only connection is taken for a while.
    let held = loop {
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        // Closed at once while the connection before still counts.
        match std::io::Read::read(&mut c, &mut [0]) {
            Err(e) if e.kind() != std::io::ErrorKind::ConnectionReset => break c,
            _ => continue,
        }
    };
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(1));
        drop(held);
    });
    let mut cfg = ClientConfig::new(&url, &token);
    cfg.max_retries = 20;
    cfg.max_backoff = Duration::from_millis(300);
    let r = Client::new(cfg).unwrap().ingest(&[json!({"body": "x"})]);
    let r = r.unwrap();
    assert!(r.accepted == 1 && r.attempts > 1, "{r:?}");
}
