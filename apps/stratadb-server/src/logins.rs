//! Limits on refused requests (ADR-0022, ADR-0068): which failed logins are
//! answered 429 instead of 401, and which refusals get an audit record of
//! their own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::net::ClientKey;

/// Clients whose failed logins are counted one by one. Further ones share
/// one count.
const MAX_CLIENTS: usize = 4096;

/// Counts events in windows of one second.
#[derive(Debug)]
struct RateWindow {
    start: Instant,
    count: u32,
}

const WINDOW: Duration = Duration::from_secs(1);

impl RateWindow {
    fn new(now: Instant) -> Self {
        Self {
            start: now,
            count: 0,
        }
    }

    fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.start) >= WINDOW
    }

    /// Count one event; true if it is over `limit` for this window.
    fn over(&mut self, now: Instant, limit: u32) -> bool {
        if self.expired(now) {
            *self = Self::new(now);
        }
        self.count = self.count.saturating_add(1);
        self.count > limit
    }
}

/// What to do with a failed login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// The client failed too often: answer 429.
    pub limited: bool,
    /// Only count it in the audit log.
    pub count_only: bool,
}

#[derive(Debug)]
struct Windows {
    /// Failed logins of each client in its current window.
    clients: HashMap<ClientKey, RateWindow>,
    /// When the table was last cleared of windows that ended.
    swept: Instant,
    /// Failed logins of clients that found the table full, and of those
    /// whose address is not known.
    others: RateWindow,
    /// Failed logins that got a record of their own.
    recorded: RateWindow,
    /// Valid tokens lacking a permission; limits only their audit records.
    denials: RateWindow,
}

/// Refused requests of the last second. Consulted only for a request that
/// is refused in any case, so it cannot hold up a valid token.
#[derive(Debug)]
pub struct Refusals {
    /// Failed logins per second and client before 429.
    per_client: u32,
    /// Audit records per second for failed logins, all clients together; the
    /// same number for denials.
    records: u32,
    windows: Mutex<Windows>,
    unauthenticated: AtomicU64,
    limited: AtomicU64,
}

impl Refusals {
    pub fn new(per_client: u32, records: u32) -> Self {
        let now = Instant::now();
        Self {
            per_client,
            records,
            windows: Mutex::new(Windows {
                clients: HashMap::new(),
                swept: now,
                others: RateWindow::new(now),
                recorded: RateWindow::new(now),
                denials: RateWindow::new(now),
            }),
            unauthenticated: AtomicU64::new(0),
            limited: AtomicU64::new(0),
        }
    }

    fn windows(&self) -> MutexGuard<'_, Windows> {
        self.windows.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A missing or wrong token.
    pub fn failed_login(&self, client: Option<ClientKey>) -> Verdict {
        self.failed_login_at(client, Instant::now())
    }

    fn failed_login_at(&self, client: Option<ClientKey>, now: Instant) -> Verdict {
        let mut w = self.windows();
        let w = &mut *w;
        if w.clients.len() >= MAX_CLIENTS && now.duration_since(w.swept) >= WINDOW {
            w.swept = now;
            w.clients.retain(|_, c| !c.expired(now));
        }
        let room = w.clients.len() < MAX_CLIENTS;
        let own = client.filter(|k| room || w.clients.contains_key(k));
        let limited = match own {
            Some(k) => w
                .clients
                .entry(k)
                .or_insert_with(|| RateWindow::new(now))
                .over(now, self.per_client),
            // Whoever filled the table does not take the clear answer from
            // the others at the limit of a single client.
            None => w.others.over(now, self.records.max(self.per_client)),
        };
        // A client over its limit uses up no record of the others.
        let count_only = limited || w.recorded.over(now, self.records);
        let answered = if limited {
            &self.limited
        } else {
            &self.unauthenticated
        };
        answered.fetch_add(1, Ordering::Relaxed);
        Verdict {
            limited,
            count_only,
        }
    }

    /// A valid token without the permission needed: true if its audit
    /// record is only counted.
    pub fn denied(&self) -> bool {
        self.windows().denials.over(Instant::now(), self.records)
    }

    /// Append the series in Prometheus text format.
    pub fn render(&self, out: &mut String) {
        crate::net::family(
            out,
            "strata_auth_failures_total",
            "counter",
            "Requests refused for a missing or wrong token, by answer: 429 once a client is over its limit.",
            &[
                ("{status=\"401\"}", &self.unauthenticated),
                ("{status=\"429\"}", &self.limited),
            ],
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn client(i: u32) -> Option<ClientKey> {
        Some(ClientKey::of(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i))))
    }

    #[test]
    fn a_client_over_its_limit_takes_nothing_from_others() {
        let r = Refusals::new(3, 5);
        let t = Instant::now();
        let v = |limited, count_only| Verdict {
            limited,
            count_only,
        };
        for _ in 0..3 {
            assert_eq!(r.failed_login_at(client(1), t), v(false, false));
        }
        for _ in 0..1000 {
            assert_eq!(r.failed_login_at(client(1), t), v(true, true));
        }
        // Two records are left for the others, and their answer is clear
        // even without.
        assert_eq!(r.failed_login_at(client(2), t), v(false, false));
        assert_eq!(r.failed_login_at(client(3), t), v(false, false));
        assert_eq!(r.failed_login_at(client(4), t), v(false, true));
        // The next second starts afresh.
        let t = t + WINDOW;
        assert_eq!(r.failed_login_at(client(1), t), v(false, false));
        let mut out = String::new();
        r.render(&mut out);
        assert!(out.contains("strata_auth_failures_total{status=\"401\"} 7\n"));
        assert!(out.contains("strata_auth_failures_total{status=\"429\"} 1000\n"));
    }

    #[test]
    fn the_table_is_bounded_and_forgets() {
        let r = Refusals::new(1, 50);
        let t = Instant::now();
        let n = MAX_CLIENTS as u32;
        for i in 0..n + 40 {
            let v = r.failed_login_at(client(i), t);
            assert!(!v.limited, "client {i}");
        }
        assert_eq!(r.windows().clients.len(), MAX_CLIENTS);
        // Those in the table keep their own limit; the rest share one.
        assert!(r.failed_login_at(client(0), t).limited);
        for i in 0..10 {
            assert!(!r.failed_login_at(client(n + i), t).limited);
        }
        assert!(r.failed_login_at(client(n + 50), t).limited);
        // Once the windows ended there is room again.
        let t = t + WINDOW;
        assert!(!r.failed_login_at(client(n + 50), t).limited);
        assert_eq!(r.windows().clients.len(), 1);
        assert!(r.failed_login_at(client(n + 50), t).limited);
    }
}
