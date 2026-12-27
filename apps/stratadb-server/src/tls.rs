//! TLS for the external listener (spec §18.5, ticket H-003).
//!
//! rustls (memory-safe TLS) with the `ring` provider; TLS 1.2 and 1.3 with
//! rustls' default (modern AEAD-only) cipher suites. Handshakes run in their
//! own tasks with a timeout and a concurrency bound (also per client), so
//! slow or malicious clients cannot stall the accept loop.
//!
//! [`Certificates`] replaces the certificate and key of a running server
//! (ADR-0068).

use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use stratadb_common::{Error, Result};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Semaphore};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

use crate::net::{ClientListener, ClientStream, Clients, ConnLimits, ConnStats, Refused, Timeout};

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_CONCURRENT_HANDSHAKES: usize = 256;
/// Handshakes in progress for one client, unless many share its address
/// (loopback and trusted proxies).
pub const MAX_CLIENT_HANDSHAKES: usize = MAX_CONCURRENT_HANDSHAKES / 4;
/// How often the certificate files are checked for changes.
pub const RELOAD_INTERVAL: Duration = Duration::from_secs(10);

/// Load a PEM certificate chain and private key into a server config.
pub fn load_server_config(cert: &Path, key: &Path) -> Result<Arc<rustls::ServerConfig>> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| {
            Error::invalid_input(format!("reading TLS certificate {}: {e}", cert.display()))
        })?
        .collect::<std::result::Result<_, _>>()
        .map_err(|e| {
            Error::invalid_input(format!("parsing TLS certificate {}: {e}", cert.display()))
        })?;
    if certs.is_empty() {
        return Err(Error::invalid_input(format!(
            "no certificates in {}",
            cert.display()
        )));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| {
        Error::invalid_input(format!("reading TLS private key {}: {e}", key.display()))
    })?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::internal(format!("TLS protocol setup: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| {
            Error::invalid_input(format!(
                "TLS certificate/key mismatch or unsupported key: {e}"
            ))
        })?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// DER bytes of the first (leaf) certificate in a PEM file (diagnostics).
pub fn read_leaf_certificate(cert: &Path) -> Result<Vec<u8>> {
    CertificateDer::pem_file_iter(cert)
        .map_err(|e| {
            Error::invalid_input(format!("reading TLS certificate {}: {e}", cert.display()))
        })?
        .next()
        .ok_or_else(|| Error::invalid_input(format!("no certificates in {}", cert.display())))?
        .map(|c| c.to_vec())
        .map_err(|e| {
            Error::invalid_input(format!("parsing TLS certificate {}: {e}", cert.display()))
        })
}

/// Which files these are, and in which state: device, inode and change time
/// (which `chmod` moves too) of the certificate and the key. `None` for one
/// that is missing. Symbolic links are followed.
type Version = [Option<(u64, u64, i64, i64)>; 2];

fn version(files: [&Path; 2]) -> Version {
    files.map(|p| {
        let m = std::fs::metadata(p).ok()?;
        Some((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
    })
}

/// The TLS configuration in use, and the files it is loaded from.
#[derive(Debug)]
pub struct Certificates {
    cert: PathBuf,
    key: PathBuf,
    current: RwLock<Arc<rustls::ServerConfig>>,
    last: Mutex<LastLoad>,
}

#[derive(Debug)]
struct LastLoad {
    version: Version,
    /// Why it failed; the files are tried again at every check.
    error: Option<String>,
}

impl Certificates {
    pub fn load(cert: &Path, key: &Path) -> Result<Self> {
        // Taken first: a change while loading is then seen by the next check.
        let version = version([cert, key]);
        Ok(Self {
            current: RwLock::new(load_server_config(cert, key)?),
            cert: cert.to_owned(),
            key: key.to_owned(),
            last: Mutex::new(LastLoad {
                version,
                error: None,
            }),
        })
    }

    /// For the next handshake.
    pub fn current(&self) -> Arc<rustls::ServerConfig> {
        Arc::clone(&self.current.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Load the files if they changed since the last load, or with `force`
    /// in any case. After an error the previous configuration stays in use.
    /// `None`: nothing new, or the same error as before. Blocks on the disk.
    pub fn reload(&self, force: bool) -> Option<Result<()>> {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let now = version([&self.cert, &self.key]);
        let changed = last.version != now;
        if !(force || changed || last.error.is_some()) {
            return None;
        }
        last.version = now;
        match load_server_config(&self.cert, &self.key) {
            Ok(cfg) => {
                *self.current.write().unwrap_or_else(|e| e.into_inner()) = cfg;
                last.error = None;
                Some(Ok(()))
            }
            Err(e) => {
                let known = last.error.replace(e.to_string());
                (force || changed || known != last.error).then_some(Err(e))
            }
        }
    }
}

/// Reload `certs` when their files change (checked every `interval`) and on
/// SIGHUP. Does not return; `reloaded` runs, on a thread that may block,
/// after a new certificate took effect.
pub async fn watch(
    certs: Arc<Certificates>,
    stats: Arc<ConnStats>,
    interval: Duration,
    reloaded: impl Fn() + Clone + Send + 'static,
) {
    let mut hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .map_err(|e| tracing::warn!(component = "tls", error = %e, "SIGHUP is not handled"))
        .ok();
    let mut tick = tokio::time::interval(interval);
    loop {
        let signalled = async {
            match &mut hangup {
                Some(s) => s.recv().await,
                None => std::future::pending().await,
            }
        };
        let force = tokio::select! {
            _ = tick.tick() => false,
            _ = signalled => true,
        };
        let (certs, stats, reloaded) = (Arc::clone(&certs), Arc::clone(&stats), reloaded.clone());
        let _ = tokio::task::spawn_blocking(move || {
            let Some(r) = certs.reload(force) else {
                return;
            };
            stats.certificate_loaded(r.is_ok());
            match r {
                Ok(()) => {
                    tracing::info!(component = "tls", "TLS certificate reloaded");
                    reloaded();
                }
                Err(e) => {
                    tracing::error!(component = "tls", error = %e, "TLS certificate not reloaded; the previous one stays in use")
                }
            }
        })
        .await;
    }
}

/// An `axum::serve::Listener` yielding completed TLS connections.
#[derive(Debug)]
pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<ClientStream>, SocketAddr)>,
    local: SocketAddr,
}

impl TlsListener {
    /// With the default limits and a certificate that never changes.
    pub fn new(tcp: TcpListener, cfg: Arc<rustls::ServerConfig>) -> std::io::Result<Self> {
        let clients = ClientListener::new(tcp, &ConnLimits::default(), Arc::default());
        Self::start(clients, move || Arc::clone(&cfg))
    }

    /// Every handshake uses the certificate then current.
    pub fn over(clients: ClientListener, certs: Arc<Certificates>) -> std::io::Result<Self> {
        Self::start(clients, move || certs.current())
    }

    fn start(
        mut clients: ClientListener,
        config: impl Fn() -> Arc<rustls::ServerConfig> + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        use axum::serve::Listener as _;
        let local = clients.local_addr()?;
        let (tx, rx) = mpsc::channel(64);
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_HANDSHAKES));
        let per_client = Clients::new(MAX_CLIENT_HANDSHAKES);
        let stats = Arc::clone(clients.stats());
        tokio::spawn(async move {
            loop {
                let (stream, addr) = tokio::select! {
                    c = clients.accept() => c,
                    () = tx.closed() => return,
                };
                // Shed load: too many handshakes in progress.
                let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                    stats.refused(Refused::Handshakes);
                    continue;
                };
                let share = if clients.is_shared(addr.ip()) {
                    None
                } else {
                    let share = per_client.take(addr.ip());
                    if share.is_none() {
                        stats.refused(Refused::ClientHandshakes);
                        continue;
                    }
                    share
                };
                let handshake = TlsAcceptor::from(config()).accept(stream);
                let (conn_tx, stats) = (tx.clone(), Arc::clone(&stats));
                tokio::spawn(async move {
                    let _places = (permit, share);
                    match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
                        Ok(Ok(tls)) => {
                            let _ = conn_tx.send((tls, addr)).await;
                        }
                        Ok(Err(e)) => {
                            tracing::debug!(component = "tls", error = %e, "handshake failed")
                        }
                        Err(_) => stats.timed_out(Timeout::Handshake),
                    }
                });
            }
        });
        Ok(Self { rx, local })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<ClientStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.rx.recv().await {
            Some(conn) => conn,
            // The acceptor task only stops when the listener is dropped.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.local)
    }
}
