# Next session

A short handoff. What each finished task consists of, with code and test
pointers, is in [SESSION_HISTORY.md](SESSION_HISTORY.md); state per feature in
[IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md); the backlog in
[TASKS.md](TASKS.md).

## State of the tree
- Branch `master`, 21 commits up to `29ceb2e` (2026-12-07), pushed to GitHub, plus
  the work of 2026-12-26 on top of it (first section of CHANGELOG.md).
- The owner commits at any time. Keep mutation backups and scratch files outside
  the repository. `crates/stratadb-storage/src/colcache.rs.mutbak` is such a
  leftover, tracked since `80b59eb`; it is not compiled and can be deleted.
- `tests/fixtures/` holds golden files of the persistent formats. Never
  regenerate them.
- **Tests:** the nightly run of 2026-12-25 on Linux passed (677 passed, 39
  ignored), as did 18 of the 19 nightly runs of this commit; the one of
  2026-12-22 failed in a bench timing test (`CLIENT_BOUND`). `scripts/check.sh`
  is the local gate. The work of 2026-12-26 passed its steps on macOS: 850 of 852
  tests, 39 ignored. The other two, `open_loop_with_capacity_tracks_the_offered_rate`
  and `runs_end_to_end_and_records_everything` (`stratadb-bench`), need a quiet
  machine; they also fail on `29ceb2e` under the same load. Run them again on one:
  `cargo test -p stratadb-bench`. Nothing of this work has run on Linux yet.

## Done
- Phases 1–6: the single-node product (storage, recovery, queries, indexes, HTTP
  and OTLP, security, retention, backup, SDKs, CLI, fuzzing).
- Phase 9 (P0): the measurement system.
- Phase 10 (P1 + A0), except the ☐ items in TASKS.md.
- Most of phases 11 and 12, and result reuse from phase 13 (ROADMAP.md).
- StrataStudio, the web UI (docs/studio/STATUS.md), rebuilt after pgAdmin 4
  (ADR-0062).

Distributed mode (phases 7–8) has not started, by design.

## Known failures
- **The `ci` workflow has never passed** (18 runs up to `29ceb2e`). Fixes are in the
  tree; **no CI run has proven them yet**:
  - clippy on Linux (`large_enum_variant`): the pattern is boxed;
  - `cargo audit`: `parquet` 59.3.3 (no `thrift`) and `serde_json` 1.0.157;
  - `fuzz-smoke`: runs `cargo +nightly fuzz` with exported seeds. No target has been
    built to the end with the new command, not even locally;
  - `check` on macOS: Go 1.26 there, because programs built with Go 1.22 lack
    `LC_UUID` and macOS 26 does not start them. One job's failure no longer
    cancels the other, and one crate's failure no longer hides the next;
  - `open_loop_counts_queueing_from_intended_time` compares with the sleep it
    measured, because a 5 ms sleep takes about 20 ms on that runner;
  - `parquet-interop`: `rustfmt` and `clippy` are installed at the start; `rustup`
    stopped with a conflict when it added them in the middle of the job.
  - **Still expected to fail on macOS:** `runs_end_to_end_and_records_everything`
    (`stratadb-bench`), which the harness flags `CLIENT_BOUND` on that runner.
- The debug build of `deep_queries.rs` runs the parser on a 1 MiB stack and needs up
  to 883 KiB of it on macOS arm64. If it aborts on Linux, make the frames of
  `Parser::predicate` and `Parser::function` smaller rather than the stack larger.
- Tests with real deadlines (WAL group commit, open-loop bench load, the
  compaction throttle, the read-latency baseline in `io_latency.rs`) can fail on a
  loaded machine. Rerun the one test next to the same test on the base commit.

## Next, in order
1. **Push and watch CI** (above). It also decides whether the image still builds.
   The health check in a container needs a separate manual test.
2. **The pending end-to-end A/B** of phases 11 and 12 (P2-3, P2-4, P3), on AC
   power and an otherwise idle machine.
   - Three attempts on battery were unusable (`crc32c` read 64 ns/KiB instead of 33).
   - Baseline: this tree with the hot-path changes reverted, as described in
     report 2026-11-27-string-kernels. Git has no clean "before" build: `ac10d75`
     adds ADRs 0035–0044 at once and `80b59eb` 0052–0058.
   - Run the standard (with q15 and q16) and memtable scenarios, 3 alternating
     rounds, and the ledger (with `ilike_substring_count`). Then update the
     report and perf-status.toml.
   - Build both sides with the corrected scenario defaults: older runs measured
     the reference query path (docs/benchmarks/harness.md, Correction).
   - Measure the work of 2026-12-26 in the same session (TASKS.md, phase 12, item
     15); the "before" build is `29ceb2e`.
3. **Other reruns the reports ask for**, under the same conditions: normalized
   sort, partial cache, result cache, streamed results, cardinality estimation,
   column statistics; the JSON serializer end to end over HTTP; the column cache
   on and off; the vectorized filter query that read 0.91–0.99× after ADR-0053;
   the compaction throttle on a slow or shared device; an HTTP mixed load for
   workload classes.
4. **P0-10 and P0-11:** sustained ingest over at least 3 compaction cycles;
   device and memory baselines; startup time against segment count.
5. **StrataStudio** in Firefox and Safari, with a screen reader, and against a TLS
   server; then decide how to test the UI automatically (TASKS.md, phase 12, item 16).
6. **Engine work open in TASKS.md:** spill to disk, an io_uring backend, CPU and
   read budgets for compaction, two-level and streaming aggregation, typed
   numeric columns, a native columnar protocol, exact `count(DISTINCT)` and
   `topK`, CPU and I/O quotas.

## Before benchmarking
- `pmset -g batt` must show AC power, and `uptime` a low load; look at the top
  processes. External load and battery power have invalidated several A/Bs.
- Run in the foreground: macOS may put a background process on efficiency cores.
- Use the ledger (`strata-bench ledger --path X --write`, interleaved base and new
  runs) for small changes: it is much steadier than the scenarios.
- Commit the raw results next to the report (docs/benchmarks/methodology.md). 18
  of the 42 reports lack them.
- Linux containers run through colima on the owner's machine (SESSION_HISTORY.md,
  ADR-0057).

## Owner actions required
1. Choose a license (ADR-0016) and add LICENSE.
2. Set up a private security-reporting channel and a code-of-conduct contact
   (docs/SECURITY.md, docs/CODE_OF_CONDUCT.md).
3. Provide an HW-REF-1 Linux runner for the performance gate (P0-12).
4. Decide whether audited `unsafe` SIMD kernels are allowed (ADR-0026).
5. Find an independent reviewer for the external security review (H-012).
