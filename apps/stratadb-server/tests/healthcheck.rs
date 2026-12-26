//! `strata-server healthcheck` (the container health check) against a running
//! server, over HTTP and HTTPS: it passes while the server is ready and fails
//! once the engine has failed, although the port still accepts connections.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use stratadb_common::io::{Fault, FaultyIo, PreadEngine};
use stratadb_common::TenantId;
use stratadb_schema::Event;
use stratadb_server::auth::TokenStore;
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Durability, Engine, EngineOptions};

/// Exit status and stderr of the real binary.
async fn healthcheck(addr: SocketAddr, args: &'static [&'static str]) -> (bool, String) {
    tokio::task::spawn_blocking(move || {
        let out = Command::new(env!("CARGO_BIN_EXE_strata-server"))
            .args(["healthcheck", "--addr", &addr.to_string()])
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    })
    .await
    .unwrap()
}

fn engine(dir: &Path) -> (Arc<Engine>, Arc<FaultyIo>) {
    let io = Arc::new(FaultyIo::new(Arc::new(PreadEngine::new(64))));
    let mut o = EngineOptions::new(dir.join("data"));
    o.background = false;
    o.wal.durability = Durability::Sync;
    o.io = Some(io.clone());
    (Arc::new(Engine::open(o).unwrap()), io)
}

fn app(engine: &Arc<Engine>, dir: &Path) -> axum::Router {
    router(AppState::new(
        Arc::clone(engine),
        TokenStore::load(dir).unwrap(),
        ServerConfig::default(),
    ))
}

/// A WAL fsync error puts the engine into the failed state for good.
fn fail(engine: &Engine, io: &FaultyIo) {
    io.inject(Some(".log"), Fault::FsyncEio, 1);
    let t = TenantId::new("acme").unwrap();
    engine
        .write_batch(
            &t,
            vec![Event::new(t.clone(), 1_795_170_600_000_000_000, 1)],
        )
        .unwrap_err();
    assert!(engine.failure().is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_http_reports_a_failed_engine() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, io) = engine(dir.path());
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let app = app(&engine, dir.path());
    tokio::spawn(async move { axum::serve(tcp, app).await.unwrap() });

    let (ok, err) = healthcheck(addr, &[]).await;
    assert!(ok, "{err}");
    // The image runs the TLS check first, then this one: it must not pass here.
    assert!(!healthcheck(addr, &["--tls"]).await.0);

    fail(&engine, &io);
    let (ok, err) = healthcheck(addr, &[]).await;
    assert!(!ok);
    assert!(err.contains("503") && err.contains("failed"), "{err}");
    assert!(healthcheck(addr, &["--tcp-only"]).await.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn https_reports_a_failed_engine() {
    let dir = tempfile::tempdir().unwrap();
    // The public name, as in production: not the address the check connects to.
    let ck = rcgen::generate_simple_self_signed(vec!["logs.example.com".to_owned()]).unwrap();
    let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
    let cfg = stratadb_server::tls::load_server_config(&cert, &key).unwrap();
    let (engine, io) = engine(dir.path());
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let app = app(&engine, dir.path());
    let l = stratadb_server::tls::TlsListener::new(tcp, cfg).unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

    let (ok, err) = healthcheck(addr, &["--tls"]).await;
    assert!(ok, "{err}");
    assert!(!healthcheck(addr, &[]).await.0);

    fail(&engine, &io);
    let (ok, err) = healthcheck(addr, &["--tls"]).await;
    assert!(!ok);
    assert!(err.contains("503") && err.contains("failed"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unverified_tls_is_for_loopback_only() {
    // TEST-NET-1: refused before any connection is made.
    let (ok, err) = healthcheck("192.0.2.1:7070".parse().unwrap(), &["--tls"]).await;
    assert!(!ok);
    assert!(err.contains("loopback"), "{err}");
}
