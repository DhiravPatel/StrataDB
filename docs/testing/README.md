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
| SDK conformance against a real server | `sdk/`, driven by `python_sdk.rs` and `go_sdk.rs` in the server tests | default suite; Python and Go are skipped if absent |
| Fuzzing, 14 targets | `crates/stratadb-fuzz` (mutation test), `fuzz/` (cargo-fuzz) | mutation: default suite; cargo-fuzz: by hand, needs nightly ([fuzzing.md](fuzzing.md)) |
| Benchmarks | `apps/stratadb-bench`, `benchmarks/` | [benchmark harness](../benchmarks/harness.md); CI runs the smoke scenario only |

StrataStudio's UI has no JavaScript or browser tests in the repository. Rust tests
check its assets, headers and imports; the rest was checked by hand and with browser
scripts outside the repository (docs/studio/STATUS.md).

`scripts/check.sh` runs formatting, the layer check, clippy, the full suite and
the requirement inventory check. The nightly workflow runs the suite in the
`release-checked` profile on Linux.

Failpoints (`stratadb_common::failpoint`) compile only with the `failpoints`
feature, which is enabled for test builds via dev-dependencies and must never
be enabled in release builds. Configure with `STRATADB_FAILPOINTS="name=action[@n];…"`.
Actions: `exit`, `abort`, `error`, `panic`, `off`.

Tests with real deadlines (group commit, open-loop load, the compaction throttle)
can fail on a heavily loaded machine. Rerun such a test alone, next to the same
test on the base commit, before you look for a bug.

Every bug found becomes a regression test. Long stress tests must be
`#[ignore]` and run with `cargo test -- --ignored`.

See [crash-matrix.md](crash-matrix.md) for the expected result of every crash point.
