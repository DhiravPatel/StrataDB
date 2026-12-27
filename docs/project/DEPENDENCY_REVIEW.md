# Dependency review

All runtime dependencies are open source, run locally, need no paid or hosted
service, and transmit no data. Licenses verified with `cargo metadata` on 2026-11-20;
those added on 2026-12-26 from the `license` field of the crates in the lockfile.

| Crate | Version | License | Why | Notes |
|-------|---------|---------|-----|-------|
| thiserror | 2 | MIT OR Apache-2.0 | error derive | ubiquitous, no runtime deps |
| crc32c | 0.6 | MIT OR Apache-2.0 | hardware CRC-32C | verified against RFC 3720 vectors |
| serde / serde_json | 1 (`serde_json` 1.0.157) | MIT OR Apache-2.0 | manifest JSON, JSON ingestion (`stratadb-schema` uses serde's visitor traits directly) | de-facto standard |
| parking_lot | 0.12 | MIT OR Apache-2.0 | Mutex/Condvar/RwLock with `unlocked`, timed waits, no poisoning | widely used |
| tracing | 0.1 | MIT | structured diagnostics | see tracing-subscriber |
| clap | 4 (CLI only) | MIT OR Apache-2.0 | argument parsing (spec §4 suggestion) | default features off |
| axum | 0.8 (server only) | MIT | HTTP routing, body limits (ADR-0018) | Tokio project; default features off |
| hyper | 1 (server only; `http1`, `server`) | MIT | serves each HTTP/1.1 connection with a request-head timeout and a graceful shutdown that can be bounded; `axum::serve` offers neither (ADR-0018) | already in the lockfile via axum; no new crates; default features off |
| hyper-util | 0.1 (server only; `service`, `tokio`) | MIT | adapters between hyper and tokio I/O, tokio timers and the axum router | already in the lockfile via axum; no new crates; default features off |
| tokio | 1 (server only) | MIT | async runtime, signals | io-util only in tests |
| sha2 | 0.10 (server only) | MIT OR Apache-2.0 | token verifier digests | RustCrypto |
| subtle | 2.6 (server only) | BSD-3-Clause | constant-time comparison | dalek-cryptography |
| getrandom | 0.3 (server only) | MIT OR Apache-2.0 | OS CSPRNG for token secrets | rust-random |
| fs4 | 1.1 (storage) | MIT OR Apache-2.0 | free-space query without our own `unsafe` (rustix) | disk reserve |
| rustls | 0.23 (server) | Apache-2.0 OR ISC OR MIT | TLS (ADR-0021); stable line, not the 0.24 dev prerelease | `ring` provider (Apache-2.0 AND ISC) |
| tokio-rustls | 0.26 (server) | MIT OR Apache-2.0 | async TLS streams | |
| ring | 0.17 | Apache-2.0 AND ISC | encryption at rest (ADR-0024): AES-256-GCM, HKDF-SHA256, CSPRNG | already present via rustls; now a direct dependency of `stratadb-crypto` |
| zeroize | 1 | MIT OR Apache-2.0 | clears key material on drop | already in the lockfile; no transitive deps |
| hashbrown | 0.17 (default features off) | MIT OR Apache-2.0 | `HashTable` for flat aggregation groups (ADR-0006) and, in the segment writer, the distinct values of a Bloom filter | already in the lockfile; no dependencies |
| ahash | 0.8 (`std`, `runtime-rng`) | MIT OR Apache-2.0 | randomly seeded fast hasher for aggregation groups and the index builders of the segment writer | already in the lockfile (via parquet); seed from the OS RNG |
| parquet | 59.3.3 (CLI, feature `parquet`, default-features off) | Apache-2.0 | Parquet import/export (ADR-0025) | no Arrow, no codecs; about 31 crates; transitive licenses all permissive (incl. CC0-1.0 tiny-keccak, Unicode-3.0 unicode-ident); features `snap` (BSD-3-Clause), `flate2-rust_backend` (miniz_oxide), `lz4` (lz4_flex 0.14, MIT) for import of compressed files — pure Rust |
| rcgen (dev) | 0.14 | MIT OR Apache-2.0 | test certificates | dev-only |
| flate2 | 1 (server, SDK) | MIT OR Apache-2.0 | gzip request bodies; `rust_backend` (miniz_oxide, pure Rust) | |
| toml | 0.9 (server, studio, bench, fuzz) | MIT OR Apache-2.0 | config file; benchmark scenarios | parse + serde only |
| rustix | 1 (`std`, `time`, `process`; common) | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | safe `clock_gettime(CLOCK_{PROCESS,THREAD}_CPUTIME_ID)` for CPU-time accounting (ADR-0026) and `getrlimit`/`setrlimit(RLIMIT_NOFILE)` (ADR-0027) without our own `unsafe` | already in the lockfile via tempfile and fs4; no new crates |
| ureq | 3.5 (SDK, studio) | MIT OR Apache-2.0 | blocking HTTP client with pooling; rustls + ring | default features off |
| tracing-subscriber | 0.3 (server, studio; `fmt`, `json`, `env-filter`) | MIT | JSON logs on stderr with a level filter | default features off |
| lz4_flex | 0.14 (`safe-encode`, `safe-decode`, `checked-decode`) | MIT | LZ4 for segment chunks (RFC-0001) and WAL batches (ADR-0031) | pure Rust, its safe implementation; also used by `parquet` (CLI) |
| arc-swap | 1.7 (storage) | MIT OR Apache-2.0 | lock-free publication of the engine's read view (ADR-0039) | default features off |
| memchr | 2.8 (query) | Unlicense OR MIT | SIMD substring search for `LIKE` (ADR-0038) | already in the lockfile; no dependencies |
| socket2 | 0.6 (server) | MIT OR Apache-2.0 | keepalive options of accepted connections (ADR-0040) | already a tokio dependency |
| itoa | 1 (server) | MIT OR Apache-2.0 | integers in the result serializer (ADR-0044) | already used by serde_json; no dependencies |
| zmij | 1 (server) | MIT | floats in the result serializer (ADR-0044) | already used by serde_json; no dependencies |
| http-body, bytes | 1 (server) | MIT | response body of prepared chunks (ADR-0044) | already axum dependencies |
| tempfile (dev) | 3 | MIT OR Apache-2.0 | test directories | dev-only, and in `stratadb-fuzz` |
| proptest (dev) | 1 | MIT OR Apache-2.0 | property tests | dev-only |
| libfuzzer-sys (dev) | 0.4 (`fuzz/`, outside the workspace) | (MIT OR Apache-2.0) AND NCSA | cargo-fuzz targets | never in a shipped binary |

Transitive runtime licenses: MIT, Apache-2.0, ISC (ring, rustls-webpki, untrusted), BSD-3-Clause (subtle), Unlicense OR MIT (memchr),
(MIT OR Apache-2.0) AND Unicode-3.0 (unicode-ident). All compatible with the
proposed Apache-2.0 project license (ADR-0016).

Embedded in `strata-studio`, not crates (ADR-0062): the font files Roboto 2.137
(Apache-2.0) and Source Code Pro 2.030 (OFL-1.1, reserved font name), unmodified. The
licence texts are next to them in `apps/stratadb-studio/ui/fonts/` and are served with
the UI.

Deliberately **not** adopted (ADR-0001, ADR-0006): arrow and datafusion, and
parquet as the storage format (size/build cost; adopt only with benchmark
evidence). Parquet is a CLI import/export format only.

## Audit
CI runs `cargo audit` (RustSec). `scripts/check.sh` runs it only where it is
installed. `cargo deny` is not used. The lockfile fixes every advisory known on
2026-12-26 except one notice, `chrono` being unmaintained
(RUSTSEC-2026-0543); the audit job of CI run 51984137015 passed. It covers the
workspace lockfile, not `fuzz/Cargo.lock`. Commit `29ceb2e` has four:
- **RUSTSEC-2026-0435** in `thrift` 0.17.0, which `parquet` 54 brought into the CLI
  (not the server, the studio or the SDKs). `parquet` 59 does not use `thrift`
  (ADR-0025).
- Three in `serde_json` 1.0.154, fixed in 1.0.157:
  - **RUSTSEC-2026-0650** reached the server: parsing a crafted document into a
    `Value` overflows the stack and aborts the process, so an ingest token was
    enough to stop it. JSON ingest no longer builds a `Value`, so the server is not
    affected with either version:
    `json_nested_inside_strings_does_not_stop_the_server`
    (`apps/stratadb-server/tests/http.rs`) passes with both.
  - RUSTSEC-2026-0649 (`RawValue` read from a `Map`) and RUSTSEC-2026-0659 (maps
    with `bool` keys) need code that StrataDB does not have.
