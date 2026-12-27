# Next session

A short handoff. What each finished task consists of, with code and test
pointers, is in [SESSION_HISTORY.md](SESSION_HISTORY.md); state per feature in
[IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md); the backlog in
[TASKS.md](TASKS.md).

## State of the tree
- Branch `master`, last commit `f817f26`, pushed to GitHub, plus the work of
  2026-12-27 on top of it (first section of CHANGELOG.md): fifteen changes, each
  written by one agent, reviewed by another and then joined. ADRs 0064 to 0075.
- The owner commits at any time. Keep mutation backups and scratch files outside
  the repository. `crates/stratadb-storage/src/colcache.rs.mutbak` is such a
  leftover, tracked since `80b59eb`; it is not compiled and can be deleted.
- `tests/fixtures/` holds golden files of the persistent formats. Never
  regenerate them. The only new format is version 2 of the audit log
  (docs/storage-format/audit-log-v2.md).
- **Tests of the joined tree** (macOS, loaded laptop): 1204 passed, 0 failed,
  39 ignored in 122 programs; the Studio programs were repeated after a last one-line
  fix in `charts.js`. Studio UI 30 of 30. Doc tests, clippy, fmt, layers and
  inventory pass. Data written by `f817f26` gives the same answers, and `f817f26`
  opens the directory again after this tree wrote to it (plain and encrypted; CLI).
- **Not run on it:** Linux, the changed workflows, the 39 ignored tests, the
  cargo-fuzz targets.

## Done
- Phases 1–6: the single-node product (storage, recovery, queries, indexes, HTTP
  and OTLP, security, retention, backup, SDKs, CLI, fuzzing).
- Phase 9 (P0): the measurement system.
- Phase 10 (P1 + A0), except the ☐ items in TASKS.md.
- Most of phases 11 and 12, and result reuse from phase 13 (ROADMAP.md).
- StrataStudio, the web UI (docs/studio/STATUS.md), rebuilt after pgAdmin 4
  (ADR-0062).

Distributed mode (phases 7–8) has not started, by design.

## CI and known failures
- **CI state:** run 51984137015 on `f817f26` passed `check` on Ubuntu, `docker`,
  `audit-and-sbom`, `parquet-interop` and `perf-smoke`. `fuzz-smoke` failed: the target
  `cursor` found an overflow, which is fixed now. The macOS job never got a runner, so
  there is no macOS evidence from CI. The workflow has never been green as a whole.
- **The new workflow files have not run:** actions v7 (Node 24), `GOTOOLCHAIN=auto`, Go
  modules fetched before the tests (without them the OTLP interop test was skipped at
  night), the job `studio-ui` (Chrome and its sandbox on Ubuntu are unchecked), and
  the build and the checks of the studio's image.
- **Nightly:** 3 of the last 25 runs failed: 2026-12-22 by a bench timing test, since
  rewritten, and 2026-12-05 and 06 by `elastic_cache` on an older commit.
- **Tests with real deadlines** can fail on a loaded machine: `merge_throttle.rs`,
  `io_latency.rs`, the write stalls, and in `stratadb-bench`
  `runs_end_to_end_and_records_everything` and
  `open_loop_with_capacity_tracks_the_offered_rate`. The first of these two failed as
  often on `f817f26` (2 of 6 runs against 3 of 6). Run `cargo test -p stratadb-bench` on
  a quiet machine before a release.
- **Watch on Linux:** `a_slow_but_steady_reader_gets_its_whole_response` (sockets report
  progress differently there) and `segment/tests/index_memory.rs` (peak memory as the
  system reports it).

## Next, in order
1. **Push and watch CI** (above): macOS, `fuzz-smoke` with all 14 targets, `studio-ui` and
   the studio's image are the open questions.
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
     15); the "before" build is `29ceb2e`. For that of 2026-12-27 (item 18) it is
     `f817f26`; so far only instruction counts exist.
   - **Spilling** needs its own report before it is switched on by default (ADR-0066).
3. **Other reruns the reports ask for**, under the same conditions: normalized
   sort, partial cache, result cache, streamed results, cardinality estimation,
   column statistics; the JSON serializer end to end over HTTP; the column cache
   on and off; the vectorized filter query that read 0.91–0.99× after ADR-0053;
   the compaction throttle on a slow or shared device; an HTTP mixed load for
   workload classes.
4. **P0-10 and P0-11:** sustained ingest over at least 3 compaction cycles;
   device and memory baselines; startup time against segment count.
5. **StrataStudio** in Firefox and Safari, with a screen reader, and against a TLS
   server. Run `scripts/studio_ui_test.py` after every change of the UI, of error texts
   or of `EXPLAIN`.
6. **Run the packaging once:** both systemd units, both images, the compose file.
7. **Engine work open in TASKS.md:** a merge that streams (ADR-0071), which a second size
   level needs; an io_uring backend; merging partial group tables in parallel;
   two-level and streaming aggregation; typed numeric columns; a native columnar
   protocol; CPU and I/O quotas.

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
6. Decide whether an existing empty directory stays allowed as the destination of a
   backup or a restore (ADR-0010 promises it).
