//! Client connections (spec VIII.6): socket options and the accept loop.
//!
//! Socket options (STRATA-SYS-06-009/012):
//!
//! - **`TCP_NODELAY`:** responses are written whole by the HTTP layer, so
//!   Nagle's algorithm would only add latency.
//! - **TCP keepalive:** after 60 s idle, probes every 10 s, and 6 failed
//!   probes close the connection, so a dead client stops holding its query
//!   resources.
//!
//! [`serve`] bounds what a slow, silent or greedy client can hold
//! ([`ConnLimits`], ADR-0068): open connections, in all and per client, the
//! wait for a request, and the wait for a client that stops reading. It also
//! bounds a graceful shutdown.

mod client;
mod stats;
mod stream;

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderValue, Request};
use axum::Router;
use hyper::service::Service as _;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpStream;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

pub(crate) use client::same_client;
pub use client::{current_client, ClientKey, Clients, Proxies};
pub(crate) use stats::family;
pub use stats::{ConnStats, Refused, Timeout};
pub use stream::{ClientIo, ClientListener, ClientStream};

/// Keepalive idle time before the first probe.
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);
/// Interval between probes.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// Unanswered probes before the connection is dropped.
pub const KEEPALIVE_RETRIES: u32 = 6;

/// Apply the client-connection options. Failures are logged, not fatal: the
/// connection still works without them.
pub fn tune(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        tracing::debug!(component = "net", error = %e, "TCP_NODELAY not set");
    }
    let ka = socket2::TcpKeepalive::new()
        .with_time(KEEPALIVE_IDLE)
        .with_interval(KEEPALIVE_INTERVAL);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    let ka = ka.with_retries(KEEPALIVE_RETRIES);
    if let Err(e) = socket2::SockRef::from(stream).set_tcp_keepalive(&ka) {
        tracing::debug!(component = "net", error = %e, "TCP keepalive not set");
    }
}

/// What client connections may hold, and for how long.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnLimits {
    /// Open connections. Further clients wait in the listen backlog until
    /// one closes.
    pub max_connections: usize,
    /// Open connections of one client ([`ClientKey`]); further ones are
    /// closed at once. `None`: a quarter of `max_connections`. Loopback
    /// addresses and `trusted_proxies` are exempt.
    pub max_connections_per_client: Option<usize>,
    /// Peers whose `X-Forwarded-For` names the client of a request.
    pub trusted_proxies: Proxies,
    /// Always true in the server; tests have no other addresses.
    pub exempt_loopback: bool,
    /// Longest wait for a complete request head, from its first byte or the
    /// start of the connection.
    pub head_timeout: Duration,
    /// How long a connection stays open after a response without any part
    /// of a new request.
    pub keep_alive_timeout: Duration,
    /// Longest time to receive one request body.
    pub body_timeout: Duration,
    /// Longest wait for a client that takes nothing of a response the server
    /// has ready. What it took before buys more time, up to three times this
    /// limit, so that one reading at least 8 KiB/s on average is kept.
    /// Closing the connection cancels a query that is still streaming to it.
    pub write_stall_timeout: Duration,
    /// Time open requests get to finish after the shutdown signal.
    pub shutdown_timeout: Duration,
}

impl Default for ConnLimits {
    fn default() -> Self {
        Self {
            max_connections: 10_000,
            max_connections_per_client: None,
            trusted_proxies: Proxies::default(),
            exempt_loopback: true,
            head_timeout: Duration::from_secs(75),
            // Longer than the 60 s idle time common in load balancers, which
            // must not reuse a connection the server is closing.
            keep_alive_timeout: Duration::from_secs(75),
            body_timeout: Duration::from_secs(120),
            write_stall_timeout: Duration::from_secs(30),
            // Leaves half of the service's TimeoutStopSec=60 to flush.
            shutdown_timeout: Duration::from_secs(30),
        }
    }
}

impl ConnLimits {
    /// The limit per client in force.
    pub fn per_client(&self) -> usize {
        self.max_connections_per_client
            .unwrap_or_else(|| (self.max_connections / 4).max(1))
    }
}

/// How often a limit in force is logged.
const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Serve `app` on `listener` until `signal` completes, then stop accepting
/// and wait up to `shutdown_timeout` for open requests. Returns how many
/// connections were still open then; they are closed, which cancels their
/// queries.
pub async fn serve<L>(
    mut listener: L,
    app: Router,
    limits: &ConnLimits,
    stats: &ConnStats,
    signal: impl Future<Output = ()>,
) -> usize
where
    L: axum::serve::Listener<Addr = SocketAddr>,
    L::Io: ClientIo,
{
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let (stop, _) = watch::channel(());
    let mut conns = JoinSet::new();
    let mut full_logged: Option<Instant> = None;
    let mut was_full = false;
    let mut signal = pin!(signal);
    loop {
        // Takes the slot before accepting, so waiting clients stay in the
        // backlog. Dropping this future loses neither.
        let next = async {
            let full = slots.available_permits() == 0;
            if full && !was_full {
                stats.full.fetch_add(1, Ordering::Relaxed);
            }
            was_full = full;
            if full && full_logged.is_none_or(|t| t.elapsed() >= LOG_INTERVAL) {
                full_logged = Some(Instant::now());
                tracing::warn!(
                    component = "net",
                    max_connections = limits.max_connections,
                    "connection limit reached; new clients wait"
                );
            }
            let slot = Arc::clone(&slots).acquire_owned().await;
            (slot, listener.accept().await)
        };
        tokio::select! {
            () = &mut signal => break,
            Some(_) = conns.join_next() => {}
            (Ok(slot), (io, addr)) = next => {
                let (app, limits) = (app.clone(), limits.clone());
                conns.spawn(connection(io, addr.ip(), app, limits, stop.subscribe(), slot));
            }
        }
    }
    drop(listener);
    drop(stop);
    let finished = async { while conns.join_next().await.is_some() {} };
    if tokio::time::timeout(limits.shutdown_timeout, finished)
        .await
        .is_ok()
    {
        return 0;
    }
    let open = conns.len();
    conns.shutdown().await;
    open
}

/// Serve one connection. `stop` closes it after the request in progress.
async fn connection<T: ClientIo>(
    io: T,
    peer: IpAddr,
    app: Router,
    limits: ConnLimits,
    mut stop: watch::Receiver<()>,
    _slot: OwnedSemaphorePermit,
) {
    let shared = Arc::clone(io.conn());
    let timer = stream::HeadTimer::new(Arc::clone(&shared), &limits);
    let app = TowerToHyperService::new(app);
    let proxies = limits.trusted_proxies;
    let service = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
        let client = proxies.client(peer, req.headers());
        let conn = Arc::clone(&shared);
        let response = app.call(req.map(|b| stream::RequestBody::new(b, &conn)));
        client::serving(client, async move {
            let mut r = response.await?;
            // The rest of the body would have to be read before the next
            // request, so there is none on this connection.
            if conn.body_unread() {
                r.headers_mut()
                    .insert(header::CONNECTION, HeaderValue::from_static("close"));
            }
            Ok::<_, Infallible>(r)
        })
    });
    let mut conn = pin!(hyper::server::conn::http1::Builder::new()
        .timer(timer)
        .header_read_timeout(limits.head_timeout)
        .serve_connection(TokioIo::new(io), service));
    let mut stopping = false;
    loop {
        tokio::select! {
            r = conn.as_mut() => {
                if let Err(e) = r {
                    tracing::debug!(component = "net", error = %e, "connection closed");
                }
                return;
            }
            // Fails when `serve` drops the sender: the shutdown signal.
            _ = stop.changed(), if !stopping => {
                stopping = true;
                conn.as_mut().graceful_shutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn accepted_connections_get_nodelay_and_keepalive() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let client = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server, _) = l.accept().await.unwrap();
        tune(&server);
        assert!(server.nodelay().unwrap());
        let s = socket2::SockRef::from(&server);
        assert!(s.keepalive().unwrap());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            assert_eq!(s.tcp_keepalive_time().unwrap(), KEEPALIVE_IDLE);
            assert_eq!(s.tcp_keepalive_interval().unwrap(), KEEPALIVE_INTERVAL);
            assert_eq!(s.tcp_keepalive_retries().unwrap(), KEEPALIVE_RETRIES);
        }
        drop(client.await.unwrap());
    }
}
