# ADR-0018: HTTP server framework and request execution model

- **Status:** Accepted
- **Date:** 2026-11-20
- **Spec references:** §2.1, §7.4, §18.2, §18.5, §18.9, §21

## Options
1. `axum` (on hyper + tokio + tower): maintained by the Tokio project,
   MIT, routing/extractors/body limits built in.
2. Bare `hyper` 1.x + `hyper-util`: fewer abstractions, more hand-written
   routing and body handling (more code to get wrong).
3. A non-tokio server (e.g. `tiny_http`): blocking, fewer features, weaker
   backpressure control.

## Decision
`axum` with `default-features = false` (http1, json, tokio only). The storage
engine stays synchronous (ADR-0017); handlers call it through
a blocking pool, and **semaphores bound concurrent ingest and query
requests** (excess requests get `429` + `Retry-After` immediately instead of
queueing without bound).

*Update 2026-11-26 (spec STRATA-SYS-03-014/015, ADR-0026):*
- The blocking pool is StrataDB's own `sx-blk-NN` pool (`[limits]
  blocking_threads`): threads start on demand up to a fixed maximum, and its
  queue holds every admitted request.
- `tokio::task::spawn_blocking` is no longer used; tokio's blocking pool is
  capped at 2 threads.
- Runtime threads are named `sx-net-NN` (`[limits] net_threads`).
- net + scan + blocking + 4 fixed threads must fit the budget
  `2 × logical_cpus + 32`, and the server refuses configurations that do not.

*Update 2026-12-25 (connection limits):* `net::serve` replaces `axum::serve`
in the server binary. `axum::serve` sets no timer, so it has no header
timeout, and it bounds neither the open connections nor a graceful shutdown.
- `net::serve` drives hyper's HTTP/1 connection directly. `hyper` and
  `hyper-util` become direct dependencies; both were already in the build
  through axum.
- **Cap:** a slot is taken before accepting, so clients beyond
  `max_connections` wait in the kernel's bounded listen backlog.
- **Timeouts:** a request head gets 75 s and a body 120 s. A response whose
  client takes no data for 30 s fails its connection, which cancels a query
  still streaming to it. TCP reports free buffer space in large steps (a
  client reading 16 KiB/s left the socket unwritable for up to 22 s in a macOS
  loopback test), so a very slow reader can reach this limit too. A client
  that reads, but too slowly to take one result block within the query timeout
  (at least 30 s), ends the query: the worker and its slot are never held
  without a limit.
- **Disconnects:** a query runs in its own task. When the client disconnects,
  the handler is dropped, which sets the query's cancel flag, and the task
  still records the query.
- **Shutdown:** open requests get `shutdown_timeout_ms` (30 s). After that
  their connections are closed.

*Update 2026-12-26 (ADR-0068):* the time limits are configurable, one client may
hold only part of the connections, the credentials are checked before the body
is read, and a client that reads slowly but steadily is no longer cut off.

## Security defaults
- Every data endpoint requires a bearer API token; there is **no
  unauthenticated mode and no default credential**. Tokens are created
  explicitly (`strata-server token create`) and printed once; only a SHA-256
  verifier is stored (`<data_dir>/auth/tokens.json`, mode 0600), compared in
  constant time (`subtle`). Token secrets are 256 bits from the OS CSPRNG
  (`getrandom`).
- Tenant comes from the token, never from the request.
- Listens on `127.0.0.1` by default. Because TLS is not implemented yet,
  binding a non-loopback address requires the explicit
  `--insecure-allow-remote-without-tls` flag.
- Request bodies are capped (default 8 MiB); per-event limits from
  `stratadb_schema::Limits` apply.
- Liveness/readiness/version are unauthenticated and reveal no data.

## Consequences
Adds tokio, hyper, axum, tower, sha2, subtle, getrandom (all MIT or
MIT/Apache-2.0) to the server binary only; library crates stay runtime-free.
