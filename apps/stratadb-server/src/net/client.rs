//! Who a connection or request comes from, and how many connections each
//! client has open (ADR-0068).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::HeaderMap;
use stratadb_common::{Error, Result};

/// What limits count as one client: an IPv4 address, or the /64 network of
/// an IPv6 address (one host usually has a whole /64 to choose from).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClientKey(IpAddr);

impl ClientKey {
    pub fn of(ip: IpAddr) -> Self {
        Self(match ip.to_canonical() {
            IpAddr::V6(a) => mask(IpAddr::V6(a), 64),
            v4 => v4,
        })
    }
}

impl fmt::Display for ClientKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            IpAddr::V4(a) => a.fmt(f),
            IpAddr::V6(a) => write!(f, "{a}/64"),
        }
    }
}

/// `ip` with all but its first `prefix` bits zero.
fn mask(ip: IpAddr, prefix: u8) -> IpAddr {
    match ip {
        IpAddr::V4(a) => {
            let m = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V4((a.to_bits() & m).into())
        }
        IpAddr::V6(a) => {
            let m = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
            IpAddr::V6(Ipv6Addr::from_bits(a.to_bits() & m))
        }
    }
}

/// An address or a network in CIDR notation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Network {
    base: IpAddr,
    prefix: u8,
}

impl FromStr for Network {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let bad = |why: &str| Error::invalid_input(format!("trusted proxy {s:?}: {why}"));
        let (ip, prefix) = match s.split_once('/') {
            Some((ip, p)) => (ip, Some(p)),
            None => (s, None),
        };
        let base = ip
            .parse::<IpAddr>()
            .map_err(|_| bad("not an IP address or network"))?;
        // Peers are compared as IPv4 addresses, so this would never match.
        if base.to_canonical() != base {
            return Err(bad("write it as an IPv4 address or network"));
        }
        let bits = if base.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => bits,
            // /0 would let every client name any address as its own.
            Some(p) => p
                .parse::<u8>()
                .ok()
                .filter(|p| (1..=bits).contains(p))
                .ok_or_else(|| bad(&format!("the prefix must be within 1..={bits}")))?,
        };
        let net = Self { base, prefix };
        if mask(base, prefix) != base {
            let host = mask(base, prefix);
            return Err(bad(&format!("did you mean {host}/{prefix}?")));
        }
        Ok(net)
    }
}

/// Reverse proxies whose connections carry the requests of many clients
/// (`[security] trusted_proxies`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Proxies(Arc<[Network]>);

/// Networks accepted in the list, which is searched for every connection.
const MAX_PROXIES: usize = 256;

impl Proxies {
    pub fn parse<S: AsRef<str>>(list: &[S]) -> Result<Self> {
        if list.len() > MAX_PROXIES {
            return Err(Error::invalid_input(format!(
                "at most {MAX_PROXIES} trusted proxies"
            )));
        }
        let nets = list.iter().map(|s| s.as_ref().parse::<Network>());
        Ok(Self(nets.collect::<Result<Vec<_>>>()?.into()))
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0
            .iter()
            .any(|n| n.base.is_ipv4() == ip.is_ipv4() && mask(ip, n.prefix) == n.base)
    }

    /// The client that sent a request over a connection from `peer`.
    ///
    /// Only a trusted proxy may name someone else, in `X-Forwarded-For`. Every
    /// proxy appends the address it was called from, so the list is read from
    /// its end: the first address that is not a trusted proxy is the client,
    /// and whatever stands before it was written by that client.
    pub fn client(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let mut client = peer.to_canonical();
        if !self.contains(client) {
            return client;
        }
        for value in headers.get_all("x-forwarded-for").iter().rev() {
            let Ok(value) = value.to_str() else {
                return client;
            };
            for entry in value.rsplit(',') {
                let Some(ip) = forwarded_address(entry.trim()) else {
                    return client;
                };
                client = ip;
                if !self.contains(ip) {
                    return client;
                }
            }
        }
        client
    }
}

impl fmt::Display for Proxies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, n) in self.0.iter().enumerate() {
            let sep = if i == 0 { "" } else { ", " };
            write!(f, "{sep}{}/{}", n.base, n.prefix)?;
        }
        Ok(())
    }
}

/// An `X-Forwarded-For` entry: an address, with a port in some proxies.
fn forwarded_address(s: &str) -> Option<IpAddr> {
    s.parse::<IpAddr>()
        .or_else(|_| s.parse::<SocketAddr>().map(|a| a.ip()))
        .ok()
        .map(|ip| ip.to_canonical())
}

/// Counts what each client has open, up to `limit`. A client without
/// anything open has no entry, so the table is no larger than the number of
/// connections.
#[derive(Debug)]
pub struct Clients {
    limit: usize,
    open: Mutex<HashMap<ClientKey, usize>>,
}

impl Clients {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            open: Mutex::default(),
        })
    }

    fn table(&self) -> MutexGuard<'_, HashMap<ClientKey, usize>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One more for this client, until the ticket is dropped; `None` if it
    /// has `limit` already.
    pub fn take(self: &Arc<Self>, ip: IpAddr) -> Option<ClientTicket> {
        let key = ClientKey::of(ip);
        let mut t = self.table();
        let n = t.entry(key).or_insert(0);
        if *n >= self.limit {
            return None;
        }
        *n += 1;
        Some(ClientTicket {
            clients: Arc::clone(self),
            key,
        })
    }
}

/// One place of a client in [`Clients`].
#[derive(Debug)]
pub struct ClientTicket {
    clients: Arc<Clients>,
    key: ClientKey,
}

impl Drop for ClientTicket {
    fn drop(&mut self) {
        let mut t = self.clients.table();
        if let Some(n) = t.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                t.remove(&self.key);
            }
        }
    }
}

tokio::task_local! {
    static CLIENT: IpAddr;
}

/// Run `f` with `client` as the sender of the request it serves.
pub(super) async fn serving<F: Future>(client: IpAddr, f: F) -> F::Output {
    CLIENT.scope(client, f).await
}

/// The client whose request the current task serves. `None` in a task of its
/// own (unless made with [`same_client`]) and under a server other than
/// [`super::serve`].
pub fn current_client() -> Option<IpAddr> {
    CLIENT.try_with(|c| *c).ok()
}

/// `f`, to be run as a task of its own that still serves the current request.
pub(crate) fn same_client<F: Future>(f: F) -> impl Future<Output = F::Output> {
    let client = current_client();
    async move {
        match client {
            Some(c) => CLIENT.scope(c, f).await,
            None => f.await,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn clients_are_ipv4_addresses_and_ipv6_networks() {
        let key = |s| ClientKey::of(ip(s));
        assert_ne!(key("192.0.2.1"), key("192.0.2.2"));
        assert_eq!(key("2001:db8:1:2::1"), key("2001:db8:1:2:ffff::9"));
        assert_ne!(key("2001:db8:1:2::1"), key("2001:db8:1:3::1"));
        // A dual-stack listener sees IPv4 clients as mapped addresses.
        assert_eq!(key("::ffff:192.0.2.1"), key("192.0.2.1"));
        assert_eq!(key("192.0.2.1").to_string(), "192.0.2.1");
        assert_eq!(key("2001:db8:1:2::1").to_string(), "2001:db8:1:2::/64");
    }

    #[test]
    fn a_client_has_at_most_its_limit_open_and_leaves_no_entry() {
        let c = Clients::new(2);
        let a1 = c.take(ip("192.0.2.1")).unwrap();
        let _a2 = c.take(ip("192.0.2.1")).unwrap();
        assert!(c.take(ip("192.0.2.1")).is_none());
        let b = c.take(ip("192.0.2.2")).unwrap();
        drop(a1);
        let a3 = c.take(ip("192.0.2.1")).unwrap();
        assert!(c.take(ip("192.0.2.1")).is_none());
        drop((_a2, a3, b));
        assert!(c.table().is_empty());
    }

    #[test]
    fn proxy_lists_are_checked() {
        let p = Proxies::parse(&["192.0.2.7", "10.0.0.0/8", "2001:db8::/32"]).unwrap();
        for (a, want) in [
            ("192.0.2.7", true),
            ("192.0.2.8", false),
            ("10.255.0.1", true),
            ("::ffff:10.1.1.1", true),
            ("2001:db8:ffff::1", true),
            ("2001:db9::1", false),
            ("0.0.0.10", false),
        ] {
            assert_eq!(p.contains(ip(a)), want, "{a}");
        }
        for bad in [
            "",
            "proxy.example.com",
            "0.0.0.0/0",
            "::/0",
            "10.0.0.0/33",
            "10.0.0.0/",
            "10.1.2.3/8",
            "192.0.2.1:80",
            "::ffff:10.0.0.0/104",
        ] {
            assert!(Proxies::parse(&[bad]).is_err(), "{bad:?}");
        }
        assert!(Proxies::parse(&["192.0.2.1"; MAX_PROXIES + 1]).is_err());
        assert!(!Proxies::default().contains(ip("127.0.0.1")));
    }

    #[test]
    fn only_a_trusted_proxy_may_name_the_client() {
        let p = Proxies::parse(&["10.0.0.0/8"]).unwrap();
        let client = |peer: &str, xff: &[&str]| {
            let mut h = HeaderMap::new();
            for v in xff {
                h.append("x-forwarded-for", v.parse().unwrap());
            }
            p.client(ip(peer), &h).to_string()
        };
        // Neither a stranger nor, unless listed, a loopback peer.
        assert_eq!(client("192.0.2.9", &["198.51.100.1"]), "192.0.2.9");
        assert_eq!(client("127.0.0.1", &["198.51.100.1"]), "127.0.0.1");
        assert_eq!(client("10.0.0.1", &["198.51.100.1"]), "198.51.100.1");
        // Whatever the client itself wrote stands further left.
        assert_eq!(
            client("10.0.0.1", &["203.0.113.5, 198.51.100.1, 10.0.0.2"]),
            "198.51.100.1"
        );
        assert_eq!(
            client("10.0.0.1", &["203.0.113.5", "198.51.100.1", "10.0.0.2"]),
            "198.51.100.1"
        );
        // With a port, as some proxies add it.
        assert_eq!(client("10.0.0.1", &["198.51.100.1:5555"]), "198.51.100.1");
        assert_eq!(client("10.0.0.1", &["[2001:db8::1]:5555"]), "2001:db8::1");
        // Without a usable entry it is the last proxy known.
        assert_eq!(client("10.0.0.1", &[]), "10.0.0.1");
        assert_eq!(client("10.0.0.1", &["unknown"]), "10.0.0.1");
        assert_eq!(
            client("10.0.0.1", &["198.51.100.1, bogus, 10.0.0.2"]),
            "10.0.0.2"
        );
    }
}
