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
//! [`serve`] bounds what a slow or silent client can hold ([`ConnLimits`]):
//! open connections, the wait for a request head, and the wait for a client
//! that stops reading. It also bounds a graceful shutdown.

use std::future::Future;
use std::io;
use std::pin::{pin, Pin};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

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
    /// Longest wait for a complete request head, from the start of the
    /// connection or the end of the previous response. It is therefore also
    /// how long an idle keep-alive connection stays open.
    pub head_timeout: Duration,
    /// Longest time to receive one request body.
    pub body_timeout: Duration,
    /// Longest wait for a client that takes no response data. Closing the
    /// connection cancels a query that is still streaming to it. TCP frees
    /// buffer space in large steps, so a client that reads only some
    /// kilobytes per second can reach it too.
    pub write_stall_timeout: Duration,
    /// Time open requests get to finish after the shutdown signal.
    pub shutdown_timeout: Duration,
}

impl Default for ConnLimits {
    fn default() -> Self {
        Self {
            max_connections: 10_000,
            // Longer than the 60 s idle time common in load balancers, which
            // must not reuse a connection the server is closing.
            head_timeout: Duration::from_secs(75),
            body_timeout: Duration::from_secs(120),
            write_stall_timeout: Duration::from_secs(30),
            // Leaves half of the service's TimeoutStopSec=60 to flush.
            shutdown_timeout: Duration::from_secs(30),
        }
    }
}

/// How often a full connection table is logged.
const FULL_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Serve `app` on `listener` until `signal` completes, then stop accepting
/// and wait up to `shutdown_timeout` for open requests. Returns how many
/// connections were still open then; they are closed, which cancels their
/// queries.
pub async fn serve<L: axum::serve::Listener>(
    mut listener: L,
    app: Router,
    limits: &ConnLimits,
    signal: impl Future<Output = ()>,
) -> usize {
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    let (stop, _) = watch::channel(());
    let mut conns = JoinSet::new();
    let mut full_logged: Option<Instant> = None;
    let mut signal = pin!(signal);
    loop {
        // Takes the slot before accepting, so waiting clients stay in the
        // backlog. Dropping this future loses neither.
        let next = async {
            if slots.available_permits() == 0
                && full_logged.is_none_or(|t| t.elapsed() >= FULL_LOG_INTERVAL)
            {
                full_logged = Some(Instant::now());
                tracing::warn!(
                    component = "net",
                    max_connections = limits.max_connections,
                    "connection limit reached; new clients wait"
                );
            }
            let slot = Arc::clone(&slots).acquire_owned().await;
            (slot, listener.accept().await.0)
        };
        tokio::select! {
            () = &mut signal => break,
            Some(_) = conns.join_next() => {}
            (Ok(slot), io) = next => {
                conns.spawn(connection(io, app.clone(), limits.clone(), stop.subscribe(), slot));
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
async fn connection<T: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    io: T,
    app: Router,
    limits: ConnLimits,
    mut stop: watch::Receiver<()>,
    _slot: OwnedSemaphorePermit,
) {
    let io = StallGuard {
        io,
        limit: limits.write_stall_timeout,
        timer: None,
        stalled: false,
    };
    let mut conn = pin!(hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(limits.head_timeout)
        .serve_connection(TokioIo::new(io), TowerToHyperService::new(app)));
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

/// Fails a write once the peer has taken no data for `limit`, so a client
/// that stops reading cannot hold its connection (and its query) forever.
struct StallGuard<T> {
    io: T,
    limit: Duration,
    /// Created at the first wait, then reused.
    timer: Option<Pin<Box<tokio::time::Sleep>>>,
    /// The timer runs since the first write that could not proceed.
    stalled: bool,
}

impl<T> StallGuard<T> {
    fn check<R>(&mut self, cx: &mut Context<'_>, r: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        if r.is_ready() {
            self.stalled = false;
            return r;
        }
        let limit = self.limit;
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        if !self.stalled {
            self.stalled = true;
            timer.as_mut().reset(tokio::time::Instant::now() + limit);
        }
        ready!(timer.as_mut().poll(cx));
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client stopped reading",
        )))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for StallGuard<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for StallGuard<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_write(cx, buf);
        me.check(cx, r)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_write_vectored(cx, bufs);
        me.check(cx, r)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_flush(cx);
        me.check(cx, r)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_shutdown(cx);
        me.check(cx, r)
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
