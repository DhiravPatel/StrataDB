//! Counters of the connection limits, for `GET /api/v1/metrics`.

use std::sync::atomic::{AtomicU64, Ordering};

/// A time limit that ended something ([`ConnStats::timed_out`]).
#[derive(Debug, Clone, Copy)]
pub enum Timeout {
    /// The TLS handshake.
    Handshake = 0,
    /// A request head that began to arrive (or never did on a new
    /// connection).
    Head = 1,
    /// A connection without a request.
    KeepAlive = 2,
    Body = 3,
    /// A client that took too little of its response.
    WriteStall = 4,
}

/// Why a connection was closed as soon as it was accepted.
#[derive(Debug, Clone, Copy)]
pub enum Refused {
    /// Over `max_connections_per_client`.
    ClientConnections = 0,
    /// Over one client's share of the TLS handshakes in progress.
    ClientHandshakes = 1,
    /// Over all TLS handshakes in progress.
    Handshakes = 2,
}

/// Counters shared by the listener, its connections and `/metrics`.
#[derive(Debug, Default)]
pub struct ConnStats {
    pub(super) open: AtomicU64,
    pub(super) accepted: AtomicU64,
    /// Times `max_connections` was reached.
    pub(super) full: AtomicU64,
    refused: [AtomicU64; 3],
    timeouts: [AtomicU64; 5],
    /// TLS certificate loads that failed / took effect after the start.
    reloads: [AtomicU64; 2],
}

fn add(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

impl ConnStats {
    pub fn timed_out(&self, t: Timeout) {
        add(&self.timeouts[t as usize]);
    }

    pub fn refused(&self, r: Refused) {
        add(&self.refused[r as usize]);
    }

    pub fn certificate_loaded(&self, ok: bool) {
        add(&self.reloads[usize::from(ok)]);
    }

    /// Append the series in Prometheus text format.
    pub fn render(&self, out: &mut String) {
        family(
            out,
            "strata_net_connections",
            "gauge",
            "Open client connections, those in their TLS handshake included.",
            &[("", &self.open)],
        );
        family(
            out,
            "strata_net_connections_total",
            "counter",
            "Client connections accepted (those refused as client_connections not included).",
            &[("", &self.accepted)],
        );
        family(
            out,
            "strata_net_connections_full_total",
            "counter",
            "Times limits.max_connections was reached and new clients had to wait.",
            &[("", &self.full)],
        );
        let [connections, client_handshakes, handshakes] = &self.refused;
        family(
            out,
            "strata_net_connections_refused_total",
            "counter",
            "Connections closed as soon as they were accepted, by the limit reached.",
            &[
                ("{reason=\"client_connections\"}", connections),
                ("{reason=\"client_handshakes\"}", client_handshakes),
                ("{reason=\"handshakes\"}", handshakes),
            ],
        );
        let [handshake, head, keep_alive, body, write_stall] = &self.timeouts;
        family(
            out,
            "strata_net_timeouts_total",
            "counter",
            "Connections closed (for body: requests refused) by a time limit.",
            &[
                ("{limit=\"handshake\"}", handshake),
                ("{limit=\"head\"}", head),
                ("{limit=\"keep_alive\"}", keep_alive),
                ("{limit=\"body\"}", body),
                ("{limit=\"write_stall\"}", write_stall),
            ],
        );
        let [error, ok] = &self.reloads;
        family(
            out,
            "strata_tls_reloads_total",
            "counter",
            "TLS certificate reloads; after an error the previous certificate stays in use.",
            &[("{result=\"ok\"}", ok), ("{result=\"error\"}", error)],
        );
    }
}

/// Append one family; `series` are rendered labels and their counters.
pub(crate) fn family(
    out: &mut String,
    name: &str,
    kind: &str,
    help: &str,
    series: &[(&str, &AtomicU64)],
) {
    out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
    for (labels, v) in series {
        let v = v.load(Ordering::Relaxed);
        out.push_str(&format!("{name}{labels} {v}\n"));
    }
}
