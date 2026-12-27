# StrataDB SDKs

| SDK | Path | Dependencies | Conformance run |
|-----|------|--------------|-----------------|
| Rust | `sdk/rust` (`stratadb-client`) | ureq (rustls), flate2 | `cargo test -p stratadb-client` |
| Python ≥ 3.9 | `sdk/python/stratadb_client` | standard library only | `cargo test -p stratadb-server --test python_sdk` |
| Go ≥ 1.22 | `sdk/go` (package `stratadb`) | standard library only | `cargo test -p stratadb-server --test go_sdk` |

Common contract (spec §23.1): bearer-token auth; atomic batch ingest; an
idempotency key per ingest call **reused across all of its retries**;
bounded exponential backoff with full jitter honouring `Retry-After`; only
transport errors and server errors marked `retryable` are retried (a `429`
may be marked not retryable: docs/api/http.md, Errors); gzip for bodies
≥ 1 KiB; per-attempt timeouts; cancellation (Rust/Python flag, Go `context`);
custom CA for TLS; structured errors (`kind`, `retryable`); a per-attempt
metrics hook; tokens never appear in `Debug`/`repr`/`String`.

**Custom CA.** The option that sets trusted CA certificates differs in what it
does to the default roots:

| SDK | Option | Default roots | With the option |
|-----|--------|---------------|-----------------|
| Rust | `ClientConfig::ca_pem` | Mozilla's list, built in | only the given certificates |
| Python | `ca_file` | the system's | only the given certificates |
| Go | `Config.CAPEM` | the system's | the system's plus the given certificates |

To trust a private CA and public ones in Rust or Python, put all of them in
the PEM.

**Python packaging.** `sdk/python/pyproject.toml` allows a local install
(`pip install ./sdk/python`). No SDK is published to a registry.

Each conformance suite checks the same scenarios against a real server:
partial-batch receipts, duplicate detection on retry with the same key, the
gzip path, query results, a non-retryable `invalid_input`, `401` for a bad
token, and bounded retries. The `refused` tests (`cargo test -p stratadb-client --test
refused`, and `cargo test -p stratadb-server --test clients` for Python and Go) check
that a bad token with a large batch surfaces as `401` after one attempt, and that a
connection closed by the server's limit per client is retried.
