# Session history

Implementation notes from earlier handoffs, oldest first, moved here from
NEXT_SESSION.md on 2026-12-26: where the code of each decision lives, how it is
tested, and what was left open. They describe the tree as it was when each was
written. The current state is in [IMPLEMENTATION_STATUS.md](IMPLEMENTATION_STATUS.md),
open work in [TASKS.md](TASKS.md), the reasons in [docs/adr/](../adr/README.md).

## Phases 1–6: the single-node product
Single-node product (Phases 1–5) is implemented and tested end to end:
durable storage + crash recovery, query engine, Bloom indexes, HTTP API with
TLS / token auth / RBAC / audit log, idempotent ingest, OTLP/HTTP JSON,
compaction, retention, backup/restore, disk reserve, config file, Rust SDK,
deployment files, fuzz harnesses. Phase 6 (production-candidate hardening)
is in progress: fuzzing (stable + libFuzzer, ~8.6 M executions, no crashes),
segment v2 compression (2.9× smaller), query cancellation, OpenAPI, Python/Go
SDKs, `strata doctor` are done this session. Distributed mode (Phases 7–8) has not started, by design.

Decisions (ADRs 0019–0022, 0005 and 0010):
Idempotency via WAL record type 2 + segment extension tag 1; compaction/retention
with durable `obsolete_segments`; full verified backups; rustls+ring TLS;
hash-chained audit log (admin actions fail closed); Bloom filters ext tag 2
(string values only) with A/B evidence; TOML config with flag > env > file precedence.

Done after that: segment v3 attribute shredding (2.6–4.5× on attribute
queries), OTLP/HTTP protobuf + official OTel Go exporter interop, token hot reload,
per-tenant rate/storage quotas, JSON structured logs with request ids,
`strata upgrade` with verified backup gate; **stable keyset pagination**
(E-011, ADR-0023: `execute_page`, HTTP `page_size`/`cursor`/`next_cursor`,
SDK `query_pages`/`QueryAllPages`); **vectorized `WHERE` evaluation** (E-012,
1.2–3.5× on filtered suite queries, report `2026-11-25-vectorized-ab.md`);
**power-loss simulation** (simfs recorder, 2 428 recovered states, 0
violations) and **WAL format v2** (`synced_through`; fixes fail-closed after
reordered un-synced tails); **trigram filters for LIKE** (F-005; postings F-004
deferred, ADR-0005); **export/import/shell** (`strata export` with
checkpoint/resume, idempotent `ingest --import-id`, `strata shell`); **allocation-free grouping** (1.3–3.0× on group-by
queries); **encryption at rest** (ADR-0024); **parallel segment scans** (2.2–2.6×); flat
aggregation groups (2.2× less CPU); latency histograms and query metrics;
index list/verify/rebuild; **Parquet import/export** (ADR-0025); **doctor
completeness** (§22.3: fd limit, memory budget, config, TLS expiry, backup
age, `--deep` index verification — docs/operations/doctor.md); **undecoded
group keys + top-k** (2.95× less CPU on query 08, report
`2026-11-25-raw-group-keys.md`); 5-minute libFuzzer campaign over all 14
targets (40.9 M runs, no crashes).

## Spec Parts IV–IX and phase 9 (ADR-0026)
ADR-0026 maps the spec's phases P0–P4 and A0–A4 onto roadmap phases 9–14
and resolves the conflicts: `unsafe` stays forbidden; kernels are scalar
first; io_uring comes after a portable `IoEngine`; there is no
general-purpose table claim until typed tables exist.
`docs/project/PERF_INVENTORY.md` has a row for every requirement. To update
a status, edit `docs/project/perf-status.toml` and run
`scripts/spec_inventory.py`; `check.sh` fails if the inventory is stale.

**Phase 9 (P0, measurement system) is done.** It provides:
- `strata-bench scenario`, `compare` and `ledger`;
- `benchmarks/scenarios/{smoke,standard}.toml`;
- stage metrics;
- release profiles;
- `RELEASE_DECLARATION.md`.

The gates give false verdicts on this laptop (A/A: 9 of 27), so CI runs the
smoke scenario only.

## Phase 10, first tasks (ADRs 0006, 0027, 0028)
- P1-1: a shared `sx-work-NN` scan pool replaces per-query threads
  (STRATA-SYS-01-010/006), with contention-aware parallelism; report
  2026-11-26-scan-pool.
- P1-2: thread inventory, thread budget, `sx-blk` pool,
  `/api/v1/admin/threads`.
- P1-3: read path through the I/O engine, segment file cache, sim faults
  (ADR-0027). P1-3b: the write path too, with write-fault tests.
- P1-4: `strata doctor host`, shipped sysctl.d and tuned profiles.
- P1-5: adaptive group commit and `strata doctor storage`: +50% ingest
  throughput, and commit wait close to fsync latency.
- A0-1: `scripts/check_layers.py` checks the crate graph against
  `docs/architecture/layers.toml` in check.sh and CI; the executor reads only
  through `stratadb_storage::ScanSource` (ADR-0028).

## ADR-0029: query log (A0-2)
A0-2 is **done** (ADR-0029):
- `SELECT ... FROM system.query_log` returns the tenant's own queries;
- entries live in a second engine at `<data_dir>/system/query_log`, recorded
  without blocking (a bounded queue, writer `sx-maint-02`);
- each entry has a fingerprint, `cpu_us` and the phase timings;
- the timing headers are `x-stratadb-*-us`.

`execute` takes a `Catalog`, and a bare `Snapshot` still works.

## ADR-0030: memory accounting (P1-6)
P1-6 is **done** (ADR-0030):
- the memory tracker hierarchy lives in `stratadb_common::memory`;
- the server's regions are in `apps/stratadb-server/src/memory.rs`;
- `EngineOptions.memory` / `cache_memory` / `background_memory` attach the
  engine, and `QueryOptions.memory` / `memory_wait` attach queries;
- the bench's `[engine] memory_accounting` toggle is there for A/B runs.

## ADR-0031: columnar WAL (P1-7)
P1-7 is **done** (ADR-0031): WAL v3 writes columnar, LZ4-compressed batch
payloads (record types 3–4; `stratadb_schema::columnar`).
- `[storage] wal_format_version = 2` keeps the row format for a rollback
  window.
- Fixtures: `tests/fixtures/wal-v3` and `storage-wal-v3`.
- Measured: 3.3× fewer WAL bytes and +19% ingest CPU, with LZ4 the bulk of
  it.

## ADR-0032: one fsync per WAL, in-flight I/O (P1-8)
P1-8 is **done** (ADR-0032):
- **One fsync in flight per WAL:** a rotation-during-sync bug was found and
  fixed.
- **Wake-ups:** broadcast and sharded designs were measured slower, so
  parking_lot is kept and the wake histogram is new.
- **In-flight I/O:** a per-device gate (`io_max_inflight_per_device`).

The harness is `crates/stratadb-wal/tests/commit_wakeup.rs`. When
benchmarking, check `uptime` and the top processes first: external load
invalidated one A/B this session.

## ADR-0033: columnar memtable (A1-1)
A1-1 is **done** (ADR-0033): a columnar memtable.
- Column chunks with a published row count, snapshots at O(chunks), and
  zone-map pruning (`QueryStats.memory_chunks_pruned`).
- Replay goes straight into columns.
- Benchmark: `benchmarks/scenarios/memtable.toml`. The dataset knobs
  `max_flushes` and `final_flush` keep rows unflushed.

## ADR-0034: typed string columns and selections (A1-2)
A1-2 is **done** (ADR-0034):
- **`StrColumn`:** plain or dictionary.
- **Kernels:** the dictionary filter and group-key kernels.
- **Selections:** per-chunk selections (`Selected`) and the `count(*)` fast
  path.

Evidence for changes like this one comes from the ledger (`strata-bench
ledger --path X --write`, interleaved base and new runs); it is far steadier
than the scenarios.

## ADR-0035: state machines (A1-3)
A1-3 is **done** (ADR-0035): the spec IX.22 state machines.
- `stratadb_common::state` holds the tables (a test checks them against the
  spec text) and `Tracker`. An illegal edge is counted and logged, and
  `debug_assert`s, so tests catch it.
- **Drivers:** query and insert in `apps/stratadb-server/src/lib.rs`; WAL
  segment in `stratadb-wal`; merge task in `engine/maintenance.rs`
  (`rewrite`); server, table and device in
  `apps/stratadb-server/src/lifecycle.rs`, ticked every 10 s from the RSS
  sampler task.
- **Tests:** `apps/stratadb-server/tests/lifecycle.rs`,
  `crates/stratadb-wal/tests/lifecycle.rs` and
  `crates/stratadb-storage/tests/merge_lifecycle.rs`. Each is one test per
  binary, because the counters are process-wide.
- `WriteTimings.throttled` is now zero unless the write really waited.

## ADR-0036: workload classes and admission (P2-1)
P2-1 is **done** (ADR-0036): workload classes, fair scheduling and
admission.
- `stratadb_common::workload` has `WorkClass`, `Classifier`, `ClassCell`
  and `FairQueue`.
- **Scan pool:** stepped tasks (`Step`, `Tag`), per-class caps,
  `help_higher` and `higher_busy`, and `enter` guards.
- **Server:** `apps/stratadb-server/src/admission.rs` (admission, AIMD,
  stats), the `[workload]` config, `/api/v1/admin/workload`, and the
  `workload_class` request field.
- **Evidence:** report 2026-11-27-workload-classes. There is no overhead.
  The embedded mixed benchmark shows no latency gain, because caller
  threads outnumber cores; the guarantees are covered by tests.
- **Scenario:** `benchmarks/scenarios/workload.toml`. Loads now take
  `class` and `alongside`.

## ADR-0037: metadata aggregates and code aggregation (P2-2)
P2-2 is **done** (ADR-0037).
- **Metadata answers:** `exec::MetaPlan` / `plan::MetaFilter` answer global
  `count`/`min`/`max(event_time)` from segment and window metadata.
  `ScanSource::severity_counts` is new.
- **Code aggregation:** a dense per-batch array maps dictionary/byte codes
  to groups (`KeySrc::domain`/`code`).
- **Group table:** `GroupTable` has `growth_bytes`, `heap_bytes` and
  `stats`, and EXPLAIN ANALYZE prints a "Hash table" line.
- **Switches:** `enable_metadata_aggregates` and `enable_dense_groups`.
  Tests that exercise scans now turn metadata answers off, because a plain
  `count(*)` reads no rows.
- **Bench:** the ledger's kernel operators run with metadata off;
  `count_from_metadata` is new. Plan assertions gain
  `sources_from_metadata` and `dense_group_batches`, and the standard
  scenario has q14.
- **Possible cost:** high-cardinality GROUP BY may be 2–3% slower (ledger
  0.97×; near the noise band).

## ADR-0038: string kernels and adaptive filters (P2-3)
P2-3 is **done** (ADR-0038).
- **Kernels:** `eval::LikePattern` has `memmem`/ASCII-folding fast paths;
  `vector::Conjunction` is the adaptive `AND`.
- **Planner:** `plan::fold` folds constants.
- **Columns:** `StrColumn::null_count`/`get_present` back the lazy bitmap.
- **Dependency:** `memchr` is now direct; it was already in the lock file.
- **Evidence:** in-process kernel microbenchmarks (report
  2026-11-27-string-kernels).

## ADR-0039: snapshot catalog (P2-4)
P2-4 is **done** (ADR-0039).
- **Read view:** `Shared::view` (an `ArcSwap<ReadView>`) is republished by
  `Shared::publish` under the state lock after freeze, flush and rewrite.
- **Segment lists:** `State.by_tenant` is the source of truth;
  `all_segments()` serves admin paths.
- **Registry:** a `Pins` registry backs `Engine::snapshots()`, and
  `Snapshot::set_holder` labels a snapshot.
- **Lifetime:** `EngineOptions::old_segments_lifetime` defaults to 8 min.
  Tests that check reclamation set 0.
- **Server:** `GET /api/v1/admin/snapshots`, `strata_snapshot*` /
  `strata_obsolete_*` metrics, and a retained-bytes warning in
  `lifecycle::tick`.

## ADR-0040 and ADR-0041: ordered scans, plan cache, sockets; StrataStudio
P3-1..4 are **done** (ADR-0040).
- **Ordered scans:** `exec::scan_ordered`, with `enable_ordered_scan` and
  `sources_skipped_by_order`.
- **Plan cache:** `stratadb_common::cache::ShardedLru` and the server's
  `plan_cache` (`/api/v1/admin/caches`, `[limits] plan_cache_*`).
  `Prepared` now holds `Arc<Plan>` and has `Prepared::cached`.
- **Sockets:** `server::net::tune` sets nodelay and keepalive.
- **Q-error:** `est_rows`/`q_error` in stats and the query log, and
  `strata_query_estimate_q_error`.

**StrataStudio** is built (`apps/stratadb-studio`, ADR-0041; run it with
`strata-studio serve`, see `docs/studio/README.md`). Its server requests are
done (ADR-0042).

## ADR-0042: column cache (P3-5)
P3-5 is **done** (ADR-0042).
- **Columns:** `ColumnData` buffers are `Arc`-shared.
- **Cache:** `ShardedLru` is SLRU. `stratadb_storage::colcache` is the
  opt-in decoded column cache (`column_cache_bytes`), with
  `column_cache_hits` in query stats.

## ADR-0043: normalized-key sort (P3-6)
P3-6 is **done** (ADR-0043).
- **Sort module:** `stratadb_query::sort` has the normalized keys, radix
  and pdqsort over a permutation, and the loser-tree `merge_runs`.
- **Where sorting runs:** scan tasks sort their segment's rows, and the
  query thread merges the runs. `Ctx::sorted_rows` marks the merged prefix.
- **Top-k bound:** `SharedBudget::offer_bound` plus `Ctx::refresh_bound`
  form the top-k bound (rows strictly after it are skipped). Workers
  compact from 2k, at least 64 rows, when a bound exists.
- **Switches:** `enable_normalized_sort` and `enable_topk_bound`.
- **Stats:** `sort_runs_merged` and `topk_rows_skipped`.
- **Behaviour change:** `eval::sort_cmp` compares numbers exactly.
- **Evidence:** report 2026-11-28-normalized-sort, measured on battery.
  Rerun it on AC power with the rest of the pending A/B.

## ADR-0044: columnar JSON serializer (P3-7)
P3-7 has started: the columnar JSON serializer is **done** (ADR-0044).
- **Serializer:** `apps/stratadb-server/src/json_out.rs` provides
  `write_rows`, `envelope_parts` and `ChunkedBody`.
- **Query handler:** it encodes rows inside the blocking closure
  (`EncodedRows`) and sends prefix + rows + suffix with an exact length.
- **Timestamps:** `stratadb_common::time::write_rfc3339`.
- **Dependencies:** itoa, zmij, http-body and bytes, all of them already
  in the build.
- **Next in P3-7:** the native protocol and the cost model.

## ADR-0045: partial aggregate cache
The partial aggregate cache (ARCH-09-002/003) is **done** (ADR-0045).
- **Code:**
  - `stratadb_query::partial_cache` (`PartialCache`, `CachedPartial`);
  - `groups::FrozenGroups`;
  - `plan::TimeSplit`;
  - `ScanSource::identity` (`SegmentHandle.uid`);
  - in `exec`: `PartialKey` and the hit/miss handling in
    `ScanShared::scan_one`.
- **Configuration:** `[limits] partial_cache_bytes`, default 0; capped at
  the cache region by `AppState::with_memory`.
- **Stats:** `partials_from_cache` and `rows_from_cache`.

## ADR-0046: result cache
The result cache (ARCH-09-001) is **done** (ADR-0046).
- **Code:** `stratadb_query::result_cache` (`ResultCache`) and
  `Snapshot::identity` / `SnapshotIdentity`.
- **Executor:** the hook is at the top of `execute_prepared` (the hit
  path), with a `put` after the run.
- **Server:** `[limits] result_cache_bytes`, plus `use_query_cache` and
  `query_cache_ttl_ms` on the request.

## ADR-0047: streamed results
Streamed results (06-002) are **done for HTTP results** (ADR-0047).
- **Executor:** `QueryOptions::stream` / `StreamSink`, `Ctx::emit_ready`
  and `stats.rows_streamed`.
- **Server:** `query_inner` spawns the worker and waits for the first block
  or the end (`Start`). `QueryDone` owns the bookkeeping (`respond`,
  `stream`, `finish_ok`, `failed`).
- **Body and blocks:** `json_out::StreamBody` and `write_row_objects`.

## ADR-0048: column statistics
Per-segment column statistics are **done** (ADR-0048).
- **Format:** `stratadb_segment::stats`, footer tag 4 (optional), with the
  fixture `tests/fixtures/column-stats-v1`.
- **Storage:** `SegmentHandle::column_stats`, `Pruning::add_compare` /
  `add_in`, `Pruned::Stats`, and `ScanSource::best_key` / `SortField`.
- **Executor:** `plan::stat_field`, `exec::first_sort_field` and
  `Ctx::bound_excludes`.
- **Stats:** `segments_pruned_stats`, `sources_skipped_by_bound`, and
  `QueryStats::segments_pruned()`.
- **Switches:** `EngineOptions::column_stats`, default on.
- **Encryption fix:** under encryption, replaced plaintext segments are now
  reclaimed at once rather than kept for `old_segments_lifetime`.

## ADR-0049: cardinality estimation
Cardinality estimation is **done as PARTIAL 12-003** (ADR-0049).
- **Format:** `stratadb_segment::sketch` (`DistSet`, `FieldDist`, `Hll`,
  `Hist`), footer tag 5 (optional), fixture `tests/fixtures/column-dist-v1`.
  Value hash v1 is persistent: changing it needs a new extension version.
- **Storage:** `SegmentHandle::distributions`, `ScanSource::column_stats`
  / `distributions`, `EngineOptions::column_sketches` and `[storage]
  column_sketches` / `column_stats`. The index report has `sketch_fields` /
  `sketch_bytes`.
- **Estimator:** `stratadb_query::estimate` (`estimate`, `dampened_and`,
  `distinct_after_filter`), called in `exec::run` after pruning.
  - Stats: `est_rows_matched`, `est_groups`, `est_coverage`,
    `estimate_time`, `QueryStats::estimate_q_errors`, `exec::q_error`.
  - `vector::Filter::set_priors`.
  - Switches: `enable_estimates` and `enable_filter_priors`.
- **Server:** stats fields, query-log attributes and
  `strata_query_operator_q_error{operator}`.
- **Next:** memory admission from `est_groups`; correlated-column hints.

## ADR-0050: `approx_count_distinct`
`approx_count_distinct(x)` is **done** (ADR-0050, IV.66; ARCH-06-012 PARTIAL).
- **Shared HyperLogLog:** `stratadb_common::hll` (`add`, `merge`,
  `estimate`, Ertl's estimator). The segment sketches delegate to it, with
  their fixture unchanged.
- **State:** `stratadb_query::distinct::DistinctSketch`, an exact sorted
  list of at most 256 hashes, then 4096 registers. `insert` returns heap
  growth.
- **Executor:**
  - `AggFunc::ApproxCountDistinct`; `AggState::Distinct`;
  - `AggState::update` now returns growth bytes, added to `Ctx::mem`;
  - parallel merges charge their growth;
  - the partial cache sizes each state by `AggState::heap_bytes`;
  - `QueryStats::distinct_estimated` and an EXPLAIN `Approximate:` line;
  - the server stat `distinct_estimated`.
- **Tests:** `query/tests/approx_distinct.rs`, distinct unit, property and
  multi-seed tests, and server `tests/snapshots.rs`.
- **Report:** `2026-12-03-approx-count-distinct`.

## ADR-0051: aggregate arguments in place
Aggregate arguments read in place are **done** (ADR-0051).
- **Code:** `stratadb_query::args::ArgSrc`, resolved per batch by
  `Batch::arg_source(e, hashing)`, with `present` and `hash`. Dictionary
  hashes are cached per code and charged while the batch runs.
- **Executor:** `Ctx::process` builds `arg_srcs` for `count(x)` /
  `approx_count_distinct(x)`; `process_rows` uses them before the eval
  path.
- **Switch and stats:** `QueryOptions::enable_arg_refs`;
  `QueryStats::args_in_place`, also in the server stats.
- **Tests:** `args` unit and property tests (every source against
  `eval_expr`); `query/tests/arg_refs.rs` (whole-result differential,
  generator counts, in-place detection, cache charge; the A/B is
  ignored).
- **Report:** `2026-12-04-aggregate-arguments-in-place`, 1.6–3.7×.

## ADR-0052: value aggregates in place
Value aggregates read in place are **done** (ADR-0052).
- **Code:** `args::ArgRef` (`Missing` / `Val` / `Str` / `Owned`) and
  `ArgSrc::get`. `AggState::update_ref` is the single definition of the
  aggregate semantics; `update(star, d)` wraps it. `min_max` takes an
  `ArgRef` and clones only on replace.
- **Executor:** every aggregate with a column argument gets an `ArgSrc`.
- **Tests:**
  - `args` proptest checks `get` too;
  - `exec::min_max_tests`;
  - `arg_refs.rs`: `value_aggregates_equal_the_reference_path`, which
    compares results and errors, and `value_aggregates_match_the_data`.
- **Report:** `2026-12-04-value-aggregates-in-place`, 1.7–3.9×.

## ADR-0053: borrowed row evaluation
Borrowed per-row evaluation is **done** (ADR-0053).
- **Batch:** `exec::ByScope` holds the batch's shredded and raw attribute
  columns, looked up by `(scope, &str)`. It is converted once per batch
  from storage's `(Scope, String)` maps.
- **Reader:** `Batch::datum_ref` returns `ArgRef` and is the single
  definition of a column's value. `eval_ref` borrows literals;
  `eval_expr` = `eval_ref(..).into_value()`.
- **Predicates:** `eval_truth` uses `args::compare` and `str_value` on
  borrowed operands.
- **Tests:**
  - `exec::eval_ref_tests` keeps the old evaluator verbatim as a
    reference. Its proptest compares every sub-expression's value and
    truth (512 cases); 10 mutations are caught;
  - `eval_ref_ab`, in process, is ignored;
  - `tests/attr_lookup.rs`: stability, plus the timing used across builds.
- **Report:** `2026-12-04-borrowed-row-evaluation`.
- **Open:** the vectorized-filter query read 0.91–0.99× in two noisy
  paired runs, without using the changed code. Recheck it idle.

## ADR-0054: top-k keys in place
Top-k sort keys read in place are **done** (ADR-0054).
- **Order:** `eval::sort_cmp` wraps `sort_cmp_vals(Option<&Value>, ..)`;
  `eval::sort_cmp_str` orders a borrowed string; `args::sort_cmp(&ArgRef,
  &Datum)` dispatches the forms.
- **Executor:** `Ctx::after_bound` evaluates every order key with
  `eval_ref` (so errors still surface) and compares with the bound; only
  rows that pass build outputs and key vectors.
- **Tests:**
  - `args::borrowed_sort_order_equals_sort_cmp`: exhaustive, 24 values ×
    every form;
  - the `eval_ref_tests` proptest also checks order per sub-expression;
  - `tests/sort.rs`: a paged all-ties query must still skip rows on the
    row id.
  - 8 mutations are caught.
- **Report:** `2026-12-04-topk-keys-in-place`: 1.63–2.13× over 6 paired
  rounds. Controls 0.85–1.14×. Checksums are identical.

## ADR-0055: group-table presizing
Group tables sized from `est_groups` are **done** (ADR-0055).
- **Table:** `GroupTable::reserve` / `reserve_bytes`. The hash index is
  sized for `n` groups; the arrays are reserved to the next power of two
  of `n` (states: of `n × n_aggs`). That is what growth reaches, so a low
  estimate never costs more memory.
- **Executor:** `Ctx::presize_groups`, bounded by `PRESIZE_MIN_GROUPS`
  (1,024), `PRESIZE_MAX_GROUPS` (4 Mi) and `PRESIZE_MEMORY_SHARE` (⅛ of
  the limit).
  - Charged through `Accountant::try_set_usage` (new; never waits, skips
    when the reservation does not fit).
  - `GroupHint` holds `est_groups`, `rows_matched` and `rows_scanned`.
  - **Where it applies:** the sequential table, and per-segment partials
    via `GroupHint::for_rows`. Not the merge destination (that raised the
    peak).
- **Switch and stat:** `QueryOptions::enable_group_presize`;
  `QueryStats::groups_presized` (also in the server's stats); EXPLAIN
  ANALYZE `Presized:` line.
- **Tests:** `groups::tests` (`a_reserved_table_does_not_grow`,
  `a_low_estimate_never_costs_more_than_none`), `tests/group_presize.rs`,
  and `aggregation.rs` EXPLAIN. 11 mutations are caught.
- **Report:** `2026-12-04-group-presize`:
  - table build 1.8–2.0×;
  - query CPU 0.93–1.20× (within noise; load 19–34);
  - peak memory equal.
- **Also:** `KeySrc::Eval` encodes from `eval_ref`, with no owned value
  (ADR-0054 note).
- **Next:**
  - memory admission from `est_groups`;
  - recheck ADR-0053's vectorized filter and this report on an idle
    machine;
  - correlated-column hints.

## ADR-0056: `approx_quantile`
`approx_quantile(x, q)` is **done** (ADR-0056).
- **Sketch:** `stratadb_query::quantile::QuantileSketch`: `Exact(Vec<f64>)`
  up to 256 values, then `Bins` (DDSketch, α = 1%, `MAX_BINS` 2,048 per
  sign, collapsing lowest; zero and ±∞ counters).
  - `rank(q, n)` = ⌊q·(n − 1)⌋.
  - Deterministic merges, so parallel = cached = sequential, bit for bit.
- **Wiring:**
  - `ast::Quantile` (bits, `Eq`) in `AggFunc::ApproxQuantile`;
  - the parser takes `APPROX_QUANTILE(expr, number)`;
  - `AggState::Quantile(q, sketch)`;
  - stats `quantile_estimated` / `quantile_folded`, also in the server's
    stats (added after its `json!` literal, which is at the macro's
    recursion limit);
  - an EXPLAIN `Approximate:` line.
- **Tests:**
  - `quantile::tests`: 10, including 3 property tests;
  - `tests/approx_quantile.rs`: exact against within α, paths, cache,
    memory, parse;
  - 12 mutations are caught.
- **Report:** `2026-12-04-approx-quantile`.
- **Next:**
  - one shared state for several quantiles of one argument;
  - `topK` / heavy hitters;
  - memory admission from `est_groups`;
  - recheck ADR-0053/0055 timings on an idle machine.

## ADR-0057: cgroup limits
Effective cgroup v2 limits are **done** (ADR-0057).
- **Module:** `stratadb_common::cgroup`: pure parsers plus
  `Limits::read_from(proc_self_cgroup, reader)`, which walks the cgroup and
  its ancestors (tightest quota, smallest memory). `plan_cpus(host,
  &limits)` returns `effective`, `capacity` and `source`; `cpu_plan()` and
  `limits()` are computed once; `cpu_stat()` is read live.
- **Host count:** from `/proc/self/status` `Cpus_allowed_list`, because
  std's `available_parallelism` already floors the quota. The live run
  caught this: capacity read 1.0 under 1.5.
- **Consumers:**
  - `threads::effective_cpus()`, used by `ThreadPlan` (field renamed
    `logical_cpus` → `cpus`), the scan pool default and
    `QueryOptions::parallelism`;
  - `detect_memory_limit`, whose sources are now `cgroup memory.max` /
    `cgroup memory.high` / `cgroup v1 memory.limit_in_bytes` / `physical`;
  - admission `tick_utilization`.
- **Reporting:** `render_cpu_limits` / `cpu_limits_json` in the server
  lib, the `effective resource limits` startup log, and the doctor.
- **Linux evidence:** colima is installed. Start it with `colima start`,
  and use `DOCKER_HOST=unix://$HOME/.colima/default/docker.sock` with an
  empty `DOCKER_CONFIG`, because the credential helper is missing.
  - The image is `rust:1.95-slim` with a `strata-target` volume.
  - Run `cargo test -p stratadb-common --lib cgroup::tests::live --
    --include-ignored --nocapture` under `--cpus=N`.
- **Next:**
  - `io.max` sizing, once a rate-based I/O component exists;
  - PSI `poll()` triggers (SYS-02-030);
  - per-tenant CPU/memory quotas (SYS-01-023).

## ADR-0058: elastic cache pool
The elastic cache pool is **done** (ADR-0058).
- **Pieces:**
  - `ShardedLru::set_byte_budget`;
  - `stratadb_common::cachepool::{CachePool, Reclaimable}`;
  - `MemoryTracker::{set_reclaimer, set_reclaim_exempt}`: `try_reserve`
    calls the reclaimer of the refusing node and retries once;
  - `ServerMemory` sets the reclaimer on the root, marks the cache
    region exempt, gives the query pool the limit `plan.query_elastic`,
    has `register_cache`, and has `pressure_tick` (1 s loop in
    `main.rs`);
  - `cgroup::MemoryUse` with `working_set()`.
- **Registered caches:** the main engine's column cache
  (`Engine::column_cache_reclaimable`), the query log's, and the partial
  and result caches in `AppState::with_memory`.
- **Tests:** `tests/elastic_cache.rs` (plus the ignored
  `elastic_cache_costs`), `cachepool::tests`, and the live
  `cgroup::tests::live_working_set_excludes_clean_page_cache` under
  `docker --memory=512m`.
- **Process note:** the user commits at any time. Mutation backups must
  live in the scratchpad (commit 80b59eb captured a mutated
  `colcache.rs` and a stray `colcache.rs.mutbak`; the working tree fixes
  the former, and the latter is a tracked file the owner may delete).
- **Next:**
  - evictable index filters;
  - spill;
  - PSI triggers;
  - per-tenant CPU/memory quotas (SYS-01-023).

## ADR-0059: compaction write throttle
The compaction write throttle is **done** (ADR-0059).
- **Pieces:**
  - `stratadb_common::ratelimit` (`RateLimiter`, `Clock`, `ManualClock`);
  - `stratadb_segment::write_segment_throttled` / `WriteThrottle`;
  - `stratadb_storage::throttle::MergeThrottle` (`EngineStats::merge_throttle`);
  - in `Shared`: `manifest_foreground()`, used by flush, retention read and
    set, and backup; the `foreground_waiting` and `closing` flags; and the
    `seen_manifest_*` caches that `stats()` uses via `try_lock`;
  - `Engine::{set_merge_write_rate, set_merge_boost}`;
  - in the server: `validate_merge_rate`, `foreground_idle`,
    `AppState::merge_boost_tick` (1 s loop in `main.rs`), and the
    `GET`/`PUT /api/v1/admin/compaction/throttle` endpoints.
- **Tests:** storage `tests/merge_throttle.rs` (6 tests, about 60 s at
  heavy load; plus the ignored `merge_throttle_ab`) and server
  `tests/merge_throttle.rs`.
- **Next:**
  - CPU and read budgets for compaction;
  - `oom_score_adj` (SYS-02-034).

## ADR-0060: StrataStudio workbench
The StrataStudio workbench is **done** (ADR-0060).
- **New UI modules:** `icons.js` (our SVG set), `menu.js` (menu bar and
  context menus), `charts.js` (line charts), and `browser.js`
  (Properties, SQL, Statistics, Dependencies).
- **Rewritten:** `main.js`, `tree.js`, `query.js`, `dashboard.js` and
  `app.css`.
- **Changed:** `editor.js` (gutter, `highlight`, cursor).
- **Studio backend:** proxies `whoami`, `schema` and `queries`; admin
  views `backup` and `throttle`; summary gauges for the throttle.
- **Verification:** checked in Chrome against an isolated server (port
  7391) and studio (port 7272) under load.
- **Next:**
  - a graphical explain;
  - Import/Export dialogs;
  - preferences beyond the theme.

## ADR-0061: per-device I/O latency
Per-device I/O latency is **done** (ADR-0061).
- **I/O engine:** `stratadb_common::io::{DeviceIoStats, device_name,
  dev_major_minor, MAX_DEVICES, OTHER_DEVICE}`. `Gate::new` names the
  device and `Gate::timed` records each call; `IoEngine::device_stats`
  (FaultyIo delegates); `Engine::{io_device_stats, data_device}`.
- **Server:** `render_io_latency`. The `DeviceMonitor` is two `Signal`s
  (fsync, read) with `observe_with_reads`; `Lifecycle::device_health`
  feeds `/ready`.
- **Next:**
  - an io_uring backend must fill the same histograms;
  - `oom_score_adj` (SYS-02-034);
  - CPU and read budgets for compaction.

## ADRs 0062 and 0063: the work of 2026-12-26
Committed as `f817f26`. The UI of StrataStudio after pgAdmin 4 (ADR-0062), late
materialization (ADR-0063), memtable parts (ADR-0033), and fixes for lost writes of
encrypted databases and for requests that stopped the server. The first CI run on it
found one more defect, an overflow in the page cursor.

## ADRs 0064 to 0075: the work of 2026-12-27
Fifteen changes to `f817f26`, each in a worktree of its own: an author, then a reviewer
who broke the code on purpose to test the tests. They were joined in two groups
(query, engine and server) and then into one tree.
- **Where the code is:**
  - **Query:** `parser/errors.rs`, `having.rs`, `diag.rs` (0074); `values.rs`, `topk.rs`,
    `exec/held.rs` (0064, 0065); `exec/spill/` (0066); `systable.rs` (0067);
    `kernels.rs`, `exec/coded.rs`, `exec/fold.rs` (chunk loops); `expr_index.rs`,
    `fingerprint.rs` (planning, plan keys).
  - **Storage:** `spill.rs`, `budget.rs`, `idempotency.rs` and, in `engine/`,
    `startup.rs`, `retention.rs`, `maintenance.rs`, `keys.rs`, `rekey.rs`,
    `destination.rs`, `ingest_memory.rs`, `parts.rs`.
  - **Server:** `net/`, `logins.rs`, `tls.rs` (0068); `audit/` (0069);
    `ingest_request.rs` (0073); `systables.rs` (0067).
- **Found only when the changes met:** `HAVING` on groups read back from disk; plan keys
  that ignored the case of the new reserved words; `GROUP BY 1` and `GROUP BY 2` with one
  fingerprint; the mark of a clean shutdown against offline tools; a key rewrite that
  could have been refused memory. Each has a test (`query/tests/model.rs`,
  `storage/tests/combined.rs`, `power_cut.rs`).
- **Rules for later changes:**
  - A new aggregate needs an arm in `exec/spill/codec.rs`. A new expression or token
    needs `expr_index::hash_node`, `having::class` and `PlanKey::of`.
  - A new cache keyed by query or snapshot must skip tables with `is_built()`.
  - A new metric belongs in `metrics_text()`, or `system.metrics` lacks it, and no label
    may name a tenant or a path.
  - A new kind of file sealed with a data key must be added to `data_dirs` in
    `engine/keys.rs`, or `keys rewrite --remove-old-keys` can remove its key.
  - Changes to a data directory go through `fsutil` or the I/O engine, or
    `power_cut.rs` fails. For a directory that an earlier process may have created, use
    `adopt_dir_durable`.
  - The mark of a clean shutdown stays the last write of `close`. An fsync that opening
    relies on belongs under `!clean`.
  - Never build a release with `--all-features`: it compiles in failpoints and `simfs`.
- **Longer runs:** `STRATADB_POWER_CUT_SECONDS` and `STRATADB_CRASH_SEED` for
  `power_cut.rs`.
