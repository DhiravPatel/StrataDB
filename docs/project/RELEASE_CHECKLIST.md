# Release checklist

Copy spec §34 for each release; every box needs linked evidence (test name,
report, or document). `[x]` has evidence, `[~]` is partial, `[ ]` is open.
Status for the current tree (0.0.1, unreleased):

## Data correctness
- [x] WAL framing and checksums validated — `stratadb-wal` tests
- [~] Crash recovery tested at every transition — `crash.rs` (process killed at 16 points, and at each step of turning encryption on), `crash_concurrent.rs` (the same points and at random moments with six writers; killed backups), `power_loss_sim.rs`, `power_cut.rs` (power loss while flushes, merges, retention and backups overlap with writers), `io_write_faults.rs`; a failed fsync followed by a power loss is not simulated (crash-matrix.md)
- [x] Segment round trips pass
- [x] Index results match scans — `optimized_equals_unoptimized_equals_reference`, `query/tests/{indexes,column_stats}.rs`
- [x] Compaction preserves results — `storage/tests/maintenance.rs` (equivalence proptest)
- [x] Query optimizer equivalence tests pass — `optimized_equals_unoptimized_equals_reference`
- [x] Concurrent write/read semantics documented — ADR-0017, durability.md
- [~] Schema evolution tested across versions — older WAL and segment fixtures are read (`compat.rs`, `compat_wal_v3.rs`); there is no fixture of segment v2, and no explicit schema registration to evolve
- [x] Timestamp edge cases tested — `stratadb-common::time`
- [x] Corrupt data detected and reported

## Durability
- [x] Acknowledgement semantics documented (ADR-0009)
- [x] Sync behaviour tested · [x] Group commit tested
- [x] WAL reclamation tested under crash
- [x] Disk-full behaviour tested — `disk_full_during_flush_is_retried_without_data_loss`, `disk_reserve_pauses_writes_but_not_reads_or_flushes`
- [x] Process crash recovery tested, also during a backup and with concurrent writers — `storage/tests/{crash,crash_concurrent,power_loss_sim}.rs`
- [x] Machine-loss behaviour documented (not protected without backups)

## Security
- [x] Authentication, permissions, tenant isolation — `apps/stratadb-server/tests/http.rs`
- [x] TLS — `apps/stratadb-server/tests/tls.rs` (no mTLS)
- [x] Encryption at rest — `storage/tests/encryption.rs`, encrypted power-loss simulation
- [~] Audit log — hash chain, rotation and repair tested (`audit_log.rs`, `audit_crash.rs`); removed trailing records are only detected against a hash noted elsewhere
- [x] Fuzzing — 14 targets by mutation in every test run; the cargo-fuzz job in CI builds, but has not passed yet (see Release)
- [ ] External security review — needs an independent reviewer
- [ ] Private vulnerability reporting channel — owner

## Operations
- [x] Metrics and structured logs — docs/operations/metrics.md
- [x] Backup, verify, restore, drill — `storage/tests/backup.rs`, runbook
- [x] Upgrade tool — `apps/stratadb-cli/tests/upgrade.rs`, runbook
- [x] Configuration validation, `strata doctor`
- [~] Docker, compose, systemd — CI builds the server's image and starts the binary; no container or unit has served traffic, and those of StrataStudio have not been run

## Performance
- [~] Benchmarks — harness and 42 reports, all from a shared laptop (HW-REF-7); 18 have no committed raw data
- [ ] Dedicated runner and regression gate (SYS-01-002, SYS-19-006) — owner
- [ ] Any spec Part VIII level — RELEASE_DECLARATION.md

## Release
- [ ] License — owner (ADR-0016)
- [ ] CI green — run 51984137015 on `f817f26` passed every Linux job except `fuzz-smoke` (a cursor overflow, fixed since); the macOS job got no runner, and the changed workflows have not run (NEXT_SESSION.md)
- [x] SBOM — made after `cargo audit` in the job `audit-and-sbom`, which passed in run 51984137015
- [ ] Published packages or images
