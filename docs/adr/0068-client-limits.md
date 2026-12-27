# ADR-0068: Limits per client, time limits, and refusals before the body

- **Status:** Accepted
- **Extends:** ADR-0018 (connection limits), ADR-0021 (TLS) and ADR-0022
  (failed logins in the audit log).
- **Spec references:** §18.5, §18.7, §18.9, §21; STRATA-SYS-06-009/012
- **Format:** none. Audit records gain fields in `details`; the record layout and
  the hash chain are unchanged.

## Context
ADR-0018 capped the open connections and the time a client may take, for all
clients together and with fixed values. That left these gaps:
- one address could hold every connection, or all 256 TLS handshakes;
- a response whose socket stayed unwritable for 30 s was cut off, although TCP
  reports progress only in large steps, so slow but steady readers were
  disconnected;
- a request body of up to 8 MiB was received before the token was looked at;
- failed logins shared one window of 50 per second, so one attacker decided what
  everybody else was answered (429 instead of 401) and which failures got an
  audit record;
- a new certificate needed a restart.

## Decision
### Who a client is (`net/client.rs`)
A client is an IPv4 address, or the /64 network of an IPv6 address: a host
usually has a whole /64 to choose from.

`X-Forwarded-For` is read only if the peer is in `[security] trusted_proxies`,
and from its end: the first address that is not itself a trusted proxy is the
client. What stands before it was written by that client and is ignored. A network
of prefix 0 is refused in the list, because it would let everybody name an address.

### Connections (`ClientListener`)
- One client may hold `max_connections_per_client` connections (default: a
  quarter of `max_connections`). Further ones are closed at once, before the TLS
  handshake, and counted. Of the 256 concurrent handshakes a client may have 64.
- Loopback addresses and trusted proxies are exempt, because many users share
  them. The limit cannot protect a server behind a reverse proxy from one of the
  proxy's clients: the proxy has to limit those itself.

### Time limits
`head`, `keep_alive`, `body` and `write_stall` are configurable (1 s to 1 h); the
defaults are the values used before. A head is timed from its first byte, so
`keep_alive` covers only the silence between requests. Before this one limit
covered both, and an idle connection could use up the time of the next head.

**Stalled readers (`Patience`).** Data taken buys time at 8 KiB per second, up to
three times `write_stall`; a response that was taken in full restores the whole
limit. So a client that averages 8 KiB/s is kept if its gaps (below) are shorter
than three times the limit, and one that takes a byte now and then runs out of time. The price is that a client which stops
after having read is noticed after 30 to 90 s instead of 30 s.

Largest gaps without visible progress, on macOS loopback with a client reading at a
steady rate (Python clients and servers, not this server; not measured on Linux):

| Rate | Largest gap |
|---|---|
| 8 KiB/s | 61.5 s |
| 10 KiB/s | 53 s |
| 16 KiB/s | 33 s |
| 20 KiB/s | 27 s |
| 64 KiB/s | 4.3 s |

The gaps depend on the buffers. The server itself, on macOS loopback with the default
limit and a steady reader for 200 s, kept readers of 8.5 to 32 KiB/s with the old rule
too. It cut one of 4 KiB/s after 35 s then, and does so after 182 s now.

### Credentials before the body (`authorized_body`)
The token and permission are checked from the head, and a request that fails
is answered 401, 403 or 429 without its body:
- a client that sent `Expect: 100-continue` gets the refusal instead of the
  `100 Continue`;
- a client that is already sending gets `Connection: close`. The server ends the
  response and then drops what still arrives, for at most 10 s and 64 MiB:
  closing with unread data makes TCP send a reset, which can destroy the
  response before the client has read it. The same applies to a 413.

A body may take minutes, so the token is checked again once it has arrived. One
that was revoked or expired meanwhile is refused as early as before this change:
checking again only after a slow body would let a revoked token work for up to
two reload intervals (2 s each) instead of one.

### Failed logins (`logins.rs`)
- **Answer:** the first `auth_failures_per_client_per_sec` (10) failures of a
  client in a second are answered 401, further ones 429. The table holds 4096
  clients; those that find it full share one window at the global limit.
- **Audit records:** `auth_failures_per_sec` (50) is the ceiling for records of
  their own over all clients. A client over its own limit uses none of them.
- **Nothing is lost silently:** every failure without a record is counted in
  `auth_failure_suppressed`, which names the 32 clients with the most failures and
  the number of all others.
- **A valid token is never refused for this.** The limiter is asked only once the
  token was found to be wrong or missing.

### Certificate reload (`tls::Certificates`)
The certificate and key are read again when one of the files changed (checked every
10 s) or on SIGHUP. The pair is replaced only if both load and match. Otherwise
the old one stays in use, an error is logged, and the reload is counted as failed.
Open connections keep their session. A reload is recorded in the audit log as
`tls_certificate_reloaded`.

### Metrics
Every limit has a counter: `strata_net_*`, `strata_auth_failures_total` and
`strata_tls_reloads_total` (docs/operations/metrics.md). No series names a client.

## Evidence
`apps/stratadb-server/tests/clients.rs`, `connections.rs`, `tls.rs` and
`auth_audit.rs`, on real sockets with short limits, and the unit tests in
`net/client.rs`, `net/stream.rs` and `logins.rs`. The Python, Go and Rust clients
are run against a server that refuses them (`refused.py`, `refused_test.go`,
`refused.rs`).

## Consequences
- One address gets at most 2500 connections by default. A fleet behind one NAT
  address may need a higher `max_connections_per_client`.
- Behind a reverse proxy that is not listed in `trusted_proxies`, all users
  count as one client: they share the limit of 401 answers, and a proxy on another
  host shares one connection limit.
- With TLS, SIGHUP no longer ends the server.
- Audit records of failed logins contain client addresses, which are personal data
  in some jurisdictions.
- An attacker with many addresses can still fill the 50 records per second and
  hold `max_connections` in all.

## Alternatives rejected
- **Probing the socket for progress** (small direct writes while it is reported
  full): no reliable gain in the measurements, because the client's own receive
  buffer hides its progress.
- **A longer stall limit without a rate:** a client reading one byte per interval
  would stay connected for ever.
- **429 for every request of a client with many failed logins:** users behind
  one address could lock each other out, which the limiter must never do.
- **Trusting `X-Forwarded-For` from loopback without configuration:** any local
  process could name an address.
- **Reading the rest of the body to keep the connection:** up to 8 MiB for
  someone without a valid token.
