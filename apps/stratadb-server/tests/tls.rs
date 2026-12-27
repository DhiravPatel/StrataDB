//! TLS listener: real handshakes with generated certificates, the limits per
//! client, and the replacement of the certificate at run time.

#![allow(clippy::unwrap_used, clippy::expect_used)] // test code: panics are failures

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use stratadb_server::auth::TokenStore;
use stratadb_server::net::{self, ClientListener, ConnLimits, ConnStats};
use stratadb_server::tls::{watch, Certificates, TlsListener, MAX_CLIENT_HANDSHAKES};
use stratadb_server::{router, AppState, ServerConfig};
use stratadb_storage::{Engine, EngineOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test(flavor = "multi_thread")]
async fn serves_https_and_rejects_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.signing_key.serialize_pem()).unwrap();
    let cfg = stratadb_server::tls::load_server_config(&cert, &key).unwrap();

    let mut o = EngineOptions::new(dir.path().join("data"));
    o.background = false;
    let engine = Arc::new(Engine::open(o).unwrap());
    let app = router(AppState::new(
        engine,
        TokenStore::load(dir.path()).unwrap(),
        ServerConfig::default(),
    ));
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let l = stratadb_server::tls::TlsListener::new(tcp, cfg).unwrap();
    tokio::spawn(async move {
        let (limits, stats) = (ConnLimits::default(), ConnStats::default());
        net::serve(l, app, &limits, &stats, std::future::pending()).await
    });

    // TLS client trusting only the generated certificate.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ck.cert.der().clone()).unwrap();
    let ccfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(ccfg));
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut tls = connector.connect(name, tcp).await.unwrap();
    tls.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let _ = tls.read_to_end(&mut buf).await;
    let text = String::from_utf8_lossy(&buf);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.contains("\"status\":\"ok\""));

    // Plain HTTP to the TLS port gets no HTTP response.
    let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
    plain
        .write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        plain.read_to_end(&mut buf),
    )
    .await;
    assert!(!String::from_utf8_lossy(&buf).contains("HTTP/1.1 200"));

    // Mismatched key/cert is rejected at startup.
    let other = rcgen::generate_simple_self_signed(vec!["x".to_owned()]).unwrap();
    std::fs::write(&key, other.signing_key.serialize_pem()).unwrap();
    assert!(stratadb_server::tls::load_server_config(&cert, &key).is_err());
}

/// Far longer than anything here takes.
const STUCK: Duration = Duration::from_secs(60);

/// A certificate and its key, written over the files in use.
struct Pair {
    ck: rcgen::CertifiedKey<rcgen::KeyPair>,
}

impl Pair {
    fn new() -> Self {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        Self { ck }
    }

    fn write(&self, [cert, key]: &[PathBuf; 2]) {
        std::fs::write(cert, self.ck.cert.pem()).unwrap();
        std::fs::write(key, self.ck.signing_key.serialize_pem()).unwrap();
    }

    /// Whether a server presents this certificate.
    async fn is_served_at(&self, addr: SocketAddr) -> bool {
        self.connect(addr).await.is_ok()
    }

    async fn connect(
        &self,
        addr: SocketAddr,
    ) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.ck.cert.der().clone()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        tokio_rustls::TlsConnector::from(Arc::new(cfg))
            .connect(name, tcp)
            .await
    }
}

fn files(dir: &Path) -> [PathBuf; 2] {
    ["c.pem", "k.pem"].map(|f| dir.join(f))
}

/// Serve `/` over TLS.
async fn serve(
    certs: &Arc<Certificates>,
    limits: ConnLimits,
    stats: &Arc<ConnStats>,
) -> SocketAddr {
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let clients = ClientListener::new(tcp, &limits, Arc::clone(stats));
    let l = TlsListener::over(clients, Arc::clone(certs)).unwrap();
    let stats = Arc::clone(stats);
    let app = axum::Router::new().route("/", axum::routing::get(|| async { "hello" }));
    tokio::spawn(async move { net::serve(l, app, &limits, &stats, std::future::pending()).await });
    addr
}

fn metric(stats: &ConnStats, series: &str) -> u64 {
    let mut text = String::new();
    stats.render(&mut text);
    text.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("no {series} in {text}"))
        .parse()
        .unwrap()
}

async fn wait_for(what: &str, mut ok: impl AsyncFnMut() -> bool) {
    let started = Instant::now();
    while !ok().await {
        assert!(started.elapsed() < STUCK, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn get(c: &mut (impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin)) -> String {
    c.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 1024];
    let n = tokio::time::timeout(STUCK, c.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_certificate_is_used_and_a_broken_one_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let f = files(dir.path());
    let (a, b, c) = (Pair::new(), Pair::new(), Pair::new());
    a.write(&f);
    let certs = Arc::new(Certificates::load(&f[0], &f[1]).unwrap());
    let stats = Arc::new(ConnStats::default());
    let addr = serve(&certs, ConnLimits::default(), &stats).await;
    let announced = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&announced);
    tokio::spawn(watch(
        Arc::clone(&certs),
        Arc::clone(&stats),
        Duration::from_millis(50),
        move || {
            count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        },
    ));
    let mut open = a.connect(addr).await.unwrap();
    assert!(get(&mut open).await.starts_with("HTTP/1.1 200"));
    let (ok, error) = (
        "strata_tls_reloads_total{result=\"ok\"}",
        "strata_tls_reloads_total{result=\"error\"}",
    );

    b.write(&f);
    wait_for("the new certificate", async || b.is_served_at(addr).await).await;
    assert!(!a.is_served_at(addr).await);
    // Connections keep the certificate they were made with.
    assert!(get(&mut open).await.starts_with("HTTP/1.1 200"));
    wait_for("both files", async || metric(&stats, ok) > 0).await;

    // A key that does not belong to the certificate, a file that is not a
    // certificate, and none.
    let mut errors = metric(&stats, error);
    std::fs::write(&f[1], c.ck.signing_key.serialize_pem()).unwrap();
    wait_for("the wrong key", async || metric(&stats, error) > errors).await;
    assert!(b.is_served_at(addr).await);
    errors = metric(&stats, error);
    std::fs::write(&f[0], "not a certificate").unwrap();
    wait_for("the broken file", async || metric(&stats, error) > errors).await;
    errors = metric(&stats, error);
    std::fs::remove_file(&f[0]).unwrap();
    wait_for("the missing file", async || metric(&stats, error) > errors).await;
    assert!(b.is_served_at(addr).await);
    // The same error is reported once, however often the files are read.
    errors = metric(&stats, error);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(metric(&stats, error), errors);

    let before = metric(&stats, ok);
    c.write(&f);
    wait_for("the repaired pair", async || c.is_served_at(addr).await).await;
    wait_for("its count", async || metric(&stats, ok) > before).await;
    assert_eq!(
        announced.load(std::sync::atomic::Ordering::Relaxed) as u64,
        metric(&stats, ok)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_per_client_hold_before_the_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let f = files(dir.path());
    let pair = Pair::new();
    pair.write(&f);
    let certs = Arc::new(Certificates::load(&f[0], &f[1]).unwrap());
    let limits = |per_client| ConnLimits {
        max_connections_per_client: Some(per_client),
        exempt_loopback: false,
        ..ConnLimits::default()
    };
    // Open connections.
    let stats = Arc::new(ConnStats::default());
    let addr = serve(&certs, limits(1), &stats).await;
    let mut first = pair.connect(addr).await.unwrap();
    assert!(get(&mut first).await.starts_with("HTTP/1.1 200"));
    assert!(pair.connect(addr).await.is_err());
    let refused = "strata_net_connections_refused_total{reason=\"client_connections\"}";
    assert_eq!(metric(&stats, refused), 1);
    assert!(get(&mut first).await.starts_with("HTTP/1.1 200"));
    drop(first);
    wait_for("the free place", async || pair.is_served_at(addr).await).await;

    // Handshakes that never complete.
    let stats = Arc::new(ConnStats::default());
    let addr = serve(&certs, limits(1000), &stats).await;
    let mut silent = Vec::new();
    for _ in 0..MAX_CLIENT_HANDSHAKES {
        silent.push(tokio::net::TcpStream::connect(addr).await.unwrap());
    }
    let open = "strata_net_connections";
    wait_for("all of them", async || {
        metric(&stats, open) == MAX_CLIENT_HANDSHAKES as u64
    })
    .await;
    assert!(pair.connect(addr).await.is_err());
    let refused = "strata_net_connections_refused_total{reason=\"client_handshakes\"}";
    assert_eq!(metric(&stats, refused), 1);
    silent.pop();
    wait_for("a free place", async || pair.is_served_at(addr).await).await;
}

/// The real binary: SIGHUP loads the certificate at once and does not end
/// the process.
#[tokio::test(flavor = "multi_thread")]
async fn sighup_reloads_the_certificate_of_the_server() {
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let f = files(dir.path());
    let (a, b) = (Pair::new(), Pair::new());
    a.write(&f);
    let addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let data = dir.path().join("data");
    let mut server = Kill(
        std::process::Command::new(env!("CARGO_BIN_EXE_strata-server"))
            .args(["serve", "--listen", &addr.to_string(), "--data-dir"])
            .arg(&data)
            .arg("--tls-cert")
            .arg(&f[0])
            .arg("--tls-key")
            .arg(&f[1])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_for("the start", async || a.is_served_at(addr).await).await;
    // Longer than between the binary's first two checks of the files, the
    // second of which is 10 s later.
    tokio::time::sleep(Duration::from_millis(500)).await;
    // On a machine that is busy with other things one reload can take that long
    // too. After one by the regular check, the next check is 10 s away again.
    let mut took = Vec::new();
    for pair in [&b, &a, &b] {
        pair.write(&f);
        let changed = Instant::now();
        let hup = std::process::Command::new("kill")
            .args(["-HUP", &server.0.id().to_string()])
            .status()
            .unwrap();
        assert!(hup.success());
        wait_for("the new certificate", async || {
            pair.is_served_at(addr).await
        })
        .await;
        took.push(changed.elapsed());
        if took.last().is_some_and(|t| *t < Duration::from_secs(5)) {
            break;
        }
    }
    assert!(
        took.last().is_some_and(|t| *t < Duration::from_secs(5)),
        "{took:?}: by the regular check, not by the signal"
    );
    assert!(server.0.try_wait().unwrap().is_none(), "the server ended");
    let log = stratadb_server::audit::AuditLog::path_for(&data);
    wait_for("the audit record", async || {
        std::fs::read_to_string(&log)
            .unwrap()
            .contains("tls_certificate_reloaded")
    })
    .await;
}
