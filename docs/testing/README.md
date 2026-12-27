# Testing strategy

| Layer | Where | Run |
|-------|-------|-----|
| Unit and property tests | `src/**` `#[cfg(test)]` (proptest) | `cargo test --workspace` |
| WAL error injection | `crates/stratadb-wal/tests/failpoints.rs` | default suite |
| I/O faults (short I/O, `EIO`, `ENOSPC`) under real writes and queries | `crates/stratadb-storage/tests/io_write_faults.rs`, `crates/stratadb-query/tests/io_faults.rs` | default suite |
| Engine integration | `crates/stratadb-storage/tests/` | default suite |
| Process-crash matrix, with one writer and with concurrent ones | `crates/stratadb-storage/tests/crash.rs`, `crash_concurrent.rs` | default suite |
| Power-loss simulation (lost, torn and reordered unsynced writes) | `crates/stratadb-storage/tests/power_loss_sim.rs`, `power_loss.rs` | default suite |
| Format compatibility: golden files of earlier versions, never regenerated | `tests/fixtures/`; `compat*.rs` and `encryption.rs` in `stratadb-storage`, `compat_*.rs` in `stratadb-segment`, WAL unit tests | default suite |
| Query results against an independent reference evaluator, and every optimization on against off | `crates/stratadb-query/tests/` | default suite |
| HTTP API, TLS, tenant isolation, StrataStudio | `apps/stratadb-server/tests/`, `apps/stratadb-studio/tests/` | default suite |
| StrataStudio's interface in a headless browser: its main functions, the console, names, focus, contrast, narrow windows | `scripts/studio_ui_test.py`, `scripts/studio_ui/` (ADR-0075) | `cargo build -p stratadb-server -p stratadb-studio && scripts/studio_ui_test.py`; skipped without Chrome, Chromium or Edge; own CI job |
| SDK conformance against a real server | `sdk/`, driven by `python_sdk.rs` and `go_sdk.rs` in the server tests | default suite; Python and Go are skipped if absent |
| Fuzzing, 14 targets | `crates/stratadb-fuzz` (mutation test), `fuzz/` (cargo-fuzz) | mutation: default suite; cargo-fuzz: 30 s per target in CI, longer by hand, needs nightly ([fuzzing.md](fuzzing.md)) |
| Benchmarks | `apps/stratadb-bench`, `benchmarks/` | [benchmark harness](../benchmarks/harness.md); CI runs the smoke scenario only |

`scripts/check.sh` runs formatting, the layer check, clippy, the full suite and
the requirement inventory check. The nightly workflow runs the suite in the
`release-checked` profile on Linux.

Failpoints (`stratadb_common::failpoint`) compile only with the `failpoints`
feature, which is enabled for test builds via dev-dependencies and must never
be enabled in release builds. Configure with `STRATADB_FAILPOINTS="name=action[@n];…"`.
Actions: `exit`, `abort`, `error`, `panic`, `off`.

A test must not depend on how fast the machine is:
- Check decisions about time on a simulated clock: `Wal::gather_with` (group
  commit), `Machine` in the open-loop generator, `ratelimit::Clock`.
- Otherwise assert what load cannot change: a sleep never ends early, and a
  record is synced once.
- A test that does need real time says so in its comment and compares with a
  baseline measured in the same run (`the_real_wait_ends_at_the_deadline`).

The tests of the compaction throttle (`merge_throttle.rs`), the read latency
baseline (`io_latency.rs`) and the write stalls still have real deadlines and can
fail on a heavily loaded machine. Rerun such a test alone, next to the same test on
the base commit, before you look for a bug.

Every bug found becomes a regression test. Long stress tests must be
`#[ignore]` and run with `cargo test -- --ignored`.

See [crash-matrix.md](crash-matrix.md) for the expected result of every crash point.
