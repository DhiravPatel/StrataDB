//! A client's TCP connection and the limits it is held to (ADR-0068): how
//! long it may take to send a request head, stay without a request, or leave
//! its response unread, and how an answered client that is still sending is
//! disconnected.
//!
//! [`ClientStream`] sits below TLS, so it counts what the network takes, and
//! what it drops after a response need not be decrypted.

use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::Sleep;

use super::client::{ClientTicket, Clients};
use super::stats::{ConnStats, Refused, Timeout};
use super::{ConnLimits, LOG_INTERVAL};

/// Accepts clients within their limits.
#[derive(Debug)]
pub struct ClientListener {
    tcp: TcpListener,
    limits: ConnLimits,
    clients: Arc<Clients>,
    stats: Arc<ConnStats>,
    refused_logged: Option<Instant>,
}

impl ClientListener {
    pub fn new(tcp: TcpListener, limits: &ConnLimits, stats: Arc<ConnStats>) -> Self {
        Self {
            tcp,
            clients: Clients::new(limits.per_client()),
            limits: limits.clone(),
            stats,
            refused_logged: None,
        }
    }

    pub(crate) fn stats(&self) -> &Arc<ConnStats> {
        &self.stats
    }

    /// Many users share a loopback address or a proxy, so limits per client
    /// do not apply to it.
    pub(crate) fn is_shared(&self, ip: IpAddr) -> bool {
        (self.limits.exempt_loopback && ip.to_canonical().is_loopback())
            || self.limits.trusted_proxies.contains(ip)
    }
}

impl axum::serve::Listener for ClientListener {
    type Io = ClientStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (ClientStream, SocketAddr) {
        loop {
            let (tcp, addr) = axum::serve::Listener::accept(&mut self.tcp).await;
            let ticket = if self.is_shared(addr.ip()) {
                None
            } else {
                match self.clients.take(addr.ip()) {
                    Some(t) => Some(t),
                    None => {
                        self.stats.refused(Refused::ClientConnections);
                        if self
                            .refused_logged
                            .is_none_or(|t| t.elapsed() >= LOG_INTERVAL)
                        {
                            self.refused_logged = Some(Instant::now());
                            tracing::warn!(
                                component = "net",
                                client = %addr.ip(),
                                max_connections_per_client = self.limits.per_client(),
                                "client over its connection limit; closing further ones"
                            );
                        }
                        continue;
                    }
                }
            };
            super::tune(&tcp);
            let stream =
                ClientStream::new(tcp, self.limits.write_stall_timeout, &self.stats, ticket);
            return (stream, addr);
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.tcp.local_addr()
    }
}

/// What a connection's stream, its head timer and its requests share.
#[derive(Debug)]
pub struct Conn {
    stats: Arc<ConnStats>,
    /// Bytes received; tells the head timer whether a head has begun.
    received: AtomicU64,
    /// The body of the last request was not read to its end.
    body_unread: AtomicBool,
}

impl Conn {
    pub(super) fn body_unread(&self) -> bool {
        self.body_unread.load(Ordering::Relaxed)
    }
}

/// A stream that came through a [`ClientListener`].
pub trait ClientIo: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    fn conn(&self) -> &Arc<Conn>;
}

impl ClientIo for ClientStream {
    fn conn(&self) -> &Arc<Conn> {
        &self.conn
    }
}

impl ClientIo for tokio_rustls::server::TlsStream<ClientStream> {
    fn conn(&self) -> &Arc<Conn> {
        self.get_ref().0.conn()
    }
}

/// A client's connection; see the module documentation.
#[derive(Debug)]
pub struct ClientStream {
    io: TcpStream,
    conn: Arc<Conn>,
    patience: Patience,
    /// Created at the first wait for the client, then reused.
    timer: Option<Pin<Box<Sleep>>>,
    linger: Option<Linger>,
    _ticket: Option<ClientTicket>,
}

/// How much longer the server waits for a client to take more of its
/// response.
///
/// Whether a client reads is not visible while it empties its own receive
/// buffer. TCP reports free space only in large steps: on macOS a client
/// reading 16 KiB/s left the connection without any visible progress for up
/// to 33 s, one reading 8 KiB/s for 61 s. So data taken buys time: at
/// [`MIN_READ_RATE`], up to twice the limit on top of it. A client that
/// reads faster than that on average is never cut off by a step within
/// these bounds, and one that takes next to nothing runs out of time.
#[derive(Debug)]
struct Patience {
    limit: Duration,
    left: Duration,
    /// Start of the wait in progress.
    since: Option<Instant>,
}

/// Bytes per second that a client has to take on average.
const MIN_READ_RATE: u32 = 8 * 1024;

impl Patience {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            left: limit,
            since: None,
        }
    }

    /// The client takes nothing right now. Returns when it has to have
    /// taken something.
    fn wait(&mut self, now: Instant) -> Instant {
        *self.since.get_or_insert(now) + self.left
    }

    /// The client took `n` bytes.
    fn taken(&mut self, now: Instant, n: usize) {
        if let Some(t) = self.since.take() {
            self.left = self.left.saturating_sub(now.duration_since(t));
        }
        let n = u32::try_from(n).unwrap_or(u32::MAX);
        let bought = Duration::from_secs(1) * n / MIN_READ_RATE;
        self.left = (self.left + bought).min(self.limit * 3);
    }

    /// The client took all there was.
    fn caught_up(&mut self) {
        self.since = None;
        self.left = self.left.max(self.limit);
    }
}

/// After a response to a request whose body was not read, the rest of that
/// body is received and dropped for this long. Closing with data unread
/// makes TCP reset the connection, and the client loses the response.
const LINGER: Duration = Duration::from_secs(10);
const LINGER_BYTES: usize = 64 << 20;

#[derive(Debug)]
struct Linger {
    timer: Pin<Box<Sleep>>,
    left: usize,
}

impl ClientStream {
    fn new(
        io: TcpStream,
        stall_limit: Duration,
        stats: &Arc<ConnStats>,
        ticket: Option<ClientTicket>,
    ) -> Self {
        stats.accepted.fetch_add(1, Ordering::Relaxed);
        stats.open.fetch_add(1, Ordering::Relaxed);
        Self {
            io,
            conn: Arc::new(Conn {
                stats: Arc::clone(stats),
                received: AtomicU64::new(0),
                body_unread: AtomicBool::new(false),
            }),
            patience: Patience::new(stall_limit),
            timer: None,
            linger: None,
            _ticket: ticket,
        }
    }

    /// Turns the result of a write into an error once the client has used up
    /// the server's patience.
    fn watch(
        &mut self,
        cx: &mut Context<'_>,
        written: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if let Poll::Ready(r) = written {
            if let Ok(n) = r {
                self.patience.taken(Instant::now(), n);
            }
            return Poll::Ready(r);
        }
        let waiting = self.patience.since.is_some();
        let until = self.patience.wait(Instant::now()).into();
        let timer = self
            .timer
            .get_or_insert_with(|| Box::pin(tokio::time::sleep_until(until)));
        if !waiting {
            timer.as_mut().reset(until);
        }
        ready!(timer.as_mut().poll(cx));
        self.conn.stats.timed_out(Timeout::WriteStall);
        Poll::Ready(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the client stopped reading",
        )))
    }
}

impl Drop for ClientStream {
    fn drop(&mut self) {
        self.conn.stats.open.fetch_sub(1, Ordering::Relaxed);
    }
}

impl AsyncRead for ClientStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let before = buf.filled().len();
        let r = Pin::new(&mut me.io).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        me.conn.received.fetch_add(n as u64, Ordering::Relaxed);
        r
    }
}

impl AsyncWrite for ClientStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_write(cx, buf);
        me.watch(cx, r)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.io).poll_write_vectored(cx, bufs);
        me.watch(cx, r)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    /// Reached once everything was written.
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        me.patience.caught_up();
        Pin::new(&mut me.io).poll_flush(cx)
    }

    /// Ends the response; then, if the client may still be sending a body
    /// that nobody reads, waits (within limits) until it stops.
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let linger = match &mut me.linger {
            Some(l) => l,
            None => {
                ready!(Pin::new(&mut me.io).poll_shutdown(cx))?;
                if !me.conn.body_unread() {
                    return Poll::Ready(Ok(()));
                }
                me.linger.insert(Linger {
                    timer: Box::pin(tokio::time::sleep(LINGER)),
                    left: LINGER_BYTES,
                })
            }
        };
        let mut buf = [0u8; 16 * 1024];
        loop {
            let mut b = ReadBuf::new(&mut buf);
            match Pin::new(&mut me.io).poll_read(cx, &mut b) {
                Poll::Pending => {
                    ready!(linger.timer.as_mut().poll(cx));
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Ok(())) if !b.filled().is_empty() && linger.left > 0 => {
                    linger.left = linger.left.saturating_sub(b.filled().len());
                }
                // The client is done, or gone, or sent too much.
                Poll::Ready(_) => return Poll::Ready(Ok(())),
            }
        }
    }
}

/// Times the wait for a request head. hyper asks for a timer when it begins
/// to wait: at the start of the connection and after each response.
pub(super) struct HeadTimer {
    conn: Arc<Conn>,
    head: Duration,
    keep_alive: Duration,
    /// No request yet, so silence counts as a late head.
    first: AtomicBool,
}

impl HeadTimer {
    pub(super) fn new(conn: Arc<Conn>, limits: &ConnLimits) -> Self {
        Self {
            conn,
            head: limits.head_timeout,
            keep_alive: limits.keep_alive_timeout,
            first: AtomicBool::new(true),
        }
    }
}

impl hyper::rt::Timer for HeadTimer {
    fn sleep(&self, d: Duration) -> Pin<Box<dyn hyper::rt::Sleep>> {
        self.sleep_until(Instant::now() + d)
    }

    fn sleep_until(&self, head_deadline: Instant) -> Pin<Box<dyn hyper::rt::Sleep>> {
        let begun = self.first.swap(false, Ordering::Relaxed);
        let deadline = if begun {
            head_deadline
        } else {
            Instant::now() + self.keep_alive
        };
        Box::pin(HeadSleep {
            received: self.conn.received.load(Ordering::Relaxed),
            conn: Arc::clone(&self.conn),
            head: self.head,
            begun,
            sleep: Box::pin(tokio::time::sleep_until(deadline.into())),
        })
    }
}

/// Runs for `keep_alive_timeout`, and from the first byte of a head on for
/// `head_timeout`. hyper polls it whenever it has read what there was.
struct HeadSleep {
    conn: Arc<Conn>,
    head: Duration,
    /// [`Conn::received`] when the wait began.
    received: u64,
    begun: bool,
    sleep: Pin<Box<Sleep>>,
}

impl hyper::rt::Sleep for HeadSleep {}

impl Future for HeadSleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let me = self.get_mut();
        if !me.begun && me.conn.received.load(Ordering::Relaxed) != me.received {
            me.begun = true;
            me.sleep
                .as_mut()
                .reset(tokio::time::Instant::now() + me.head);
        }
        ready!(me.sleep.as_mut().poll(cx));
        me.conn.stats.timed_out(if me.begun {
            Timeout::Head
        } else {
            Timeout::KeepAlive
        });
        Poll::Ready(())
    }
}

/// A request body that notes in its [`Conn`] whether it was read to the end.
pub(super) struct RequestBody {
    body: Incoming,
    conn: Arc<Conn>,
}

impl RequestBody {
    pub(super) fn new(body: Incoming, conn: &Arc<Conn>) -> Self {
        conn.body_unread
            .store(!body.is_end_stream(), Ordering::Relaxed);
        Self {
            body,
            conn: Arc::clone(conn),
        }
    }
}

impl Body for RequestBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        let me = self.get_mut();
        let frame = ready!(Pin::new(&mut me.body).poll_frame(cx));
        if frame.is_none() {
            me.conn.body_unread.store(false, Ordering::Relaxed);
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: Duration = Duration::from_secs(30);
    const RECEIVE_BUFFER: usize = 550_000;

    /// How long a client keeps its connection that lets `n` bytes through
    /// every `every`; at most two hours are tried.
    fn kept(n: usize, every: Duration) -> Duration {
        let start = Instant::now();
        let mut now = start;
        let mut p = Patience::new(LIMIT);
        // The server's first writes fill the buffers on both sides at once.
        p.taken(now, 2 * RECEIVE_BUFFER);
        while now - start < Duration::from_secs(7200) {
            let ends = p.wait(now);
            if now + every > ends {
                return ends - start;
            }
            now += every;
            p.taken(now, n);
        }
        now - start
    }

    #[test]
    fn steady_readers_are_kept_and_others_are_not() {
        let secs = Duration::from_secs;
        let ever = secs(7200);
        // 10 KiB/s, seen in steps of a whole receive buffer (measured: 53 s).
        assert!(kept(RECEIVE_BUFFER, secs(53)) >= ever);
        // 20 KB/s against a send buffer of 4 MB, a third of which must be
        // free before Linux reports it.
        assert!(kept(4_000_000 / 3, secs(66)) >= ever);
        // On a slow link the steps are small.
        assert!(kept(1448, Duration::from_millis(150)) >= ever);
        // Nothing at all, one byte now and then, one packet now and then.
        assert_eq!(kept(0, ever), 3 * LIMIT);
        assert!(kept(1, secs(5)) <= 3 * LIMIT + secs(5));
        assert!(kept(1448, secs(29)) <= 4 * LIMIT);
        // Steady, but below the rate.
        assert!(kept(4096, secs(1)) < secs(200));
    }

    #[test]
    fn a_new_response_has_the_whole_limit() {
        let mut p = Patience::new(LIMIT);
        let now = Instant::now();
        assert_eq!(p.wait(now), now + LIMIT);
        let late = now + LIMIT - Duration::from_secs(1);
        p.taken(late, 1);
        assert!(p.wait(late) < late + Duration::from_secs(2));
        p.caught_up();
        assert_eq!(p.wait(late), late + LIMIT);
    }
}
