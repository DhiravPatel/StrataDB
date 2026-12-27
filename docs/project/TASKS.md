# Task backlog (dependency-ordered)

Legend: ✅ done (tested) · ▶ next · ☐ pending. IDs follow spec §35.

## Done
✅ A-001 A-002 A-005 · ✅ B-001..B-005 · ✅ C-001..C-008 · ✅ D-001..D-008 ·
✅ E-001..E-012 (E-011 stable pagination, ADR-0023; E-012 vectorized filters; E-013 allocation-free grouping; E-014 parallel scans; E-015 key projection; E-016 flat groups) · ✅ F-001 F-002 · ✅ H-009 (local CLI incl. export/import/shell) · ✅ engine backpressure

## Next (in order)
1. ✅ **T-P1-PL** Power-loss simulation (`simfs` recorder + `power_loss_sim.rs`);
   found and fixed WAL fail-closed on reordered un-synced tails (WAL v2).
2. ✅ **B-006** Golden v1 fixtures (`tests/fixtures/storage-v1`).
3. ✅ **A-006** `stratadb-testkit`: deterministic synthetic dataset generator
   (spec §27.3 profiles; seeded) shared by tests and benchmarks.
4. ✅ **BENCH-1** `apps/stratadb-bench`: ingest + query-suite (§27.4) harness
   emitting raw JSON results with hardware/version metadata.
5. ✅ **A-003** tracing subscriber + structured JSON logs in the server (`x-request-id`, access log).
6. ✅ **H-001/H-002 + G-001..G-003** HTTP server (axum or hyper) **with**
   API-token auth, tenant-from-principal, batch endpoint, partial-batch
   errors, bounded request bodies, query endpoint. ADR for HTTP framework.
7. ✅ **G-006** idempotency keys with bounded dedup window (document scope).
8. ✅ Compaction (merge small segments; manifest lineage; delete inputs only
   after commit and when no snapshot holds them).
9. ✅ **H-005** retention; **H-006/H-007** backup/restore + drills.
10. ✅ F-003 bloom filters (A/B evidence). ✅ F-005 trigram filters for LIKE (A/B evidence). ⏸ F-004 postings deferred (ADR-0005: needs row groups).
11. ✅ **G-007** OTLP/HTTP JSON. ✅ **G-008** Rust, Python, Go SDKs; ✅ OTLP protobuf; ✅ OTel exporter interop (`otlp_interop`).
12. ✅ **H-011** fuzz targets (WAL parser, segment reader, manifest, query parser).
13. ✅ Disk high-watermark admission control (spec §28.4).
14. ☐ Parquet evaluation per ADR-0001.
15. ✅ **H-003** TLS. ✅ certificate reload (ADR-0068); ✅ token hot-reload; ✅ per-tenant ingest rate, storage and query-memory quotas (☐ CPU and I/O quotas, SYS-01-023).
16. ✅ **H-004** audit log. ✅ rotation and repair (ADR-0069).
17. ✅ OpenAPI document; ☐ SDK generation from it.

## Performance engineering (spec Parts IV–IX, ADR-0026)
Requirement-level status: PERF_INVENTORY.md (generated; `scripts/spec_inventory.py`).

### Phase 9: P0 measurement system ✅
- ✅ **P0-1** TOML scenario harness: warmup, repetitions of at least 5, raw
  samples, median/p95/p99/p99.9/stddev, bootstrap CI (SYS-19-001).
- ✅ **P0-2** Open-loop load generator with client-bound and saturation
  detection (SYS-19-002/003).
- ✅ **P0-3** Run manifests (SYS-19-004).
- ✅ **P0-4** Regression comparison: Mann-Whitney plus a 3% floor
  (SYS-19-005).
- ✅ **P0-5** Plan assertions in scenarios (SYS-25-002).
- ✅ **P0-6** `strata_insert_stage_seconds`, `strata_query_stage_seconds`,
  `plan_us`/`exec_us`/`queue_us` (SYS-01-001/007).
- ✅ **P0-7** Cost ledger in CPU ns, with the 5%-beyond-noise rule
  (SYS-01-015; cycles BLOCKED).
- ✅ **P0-8** Release and `release-checked` profiles, nightly job
  (SYS-18-001/005).
- ✅ **P0-9** Release declaration (SYS-38-001/002) and CI perf smoke.
- ☐ **P0-10** Sustained-ingest mode (≥ 3 compaction cycles, sustained/first-5-min ratio; SYS-01-004/005).
- ☐ **P0-11** fio/STREAM baselines in manifests (SYS-01-008); report on startup against part count with `strata-bench startup` (SYS-01-013).
- ☐ **P0-12** Dedicated HW-REF-1 runner + CI gate (SYS-01-002, SYS-19-006). Owner action.

### Phase 10: P1 + A0 (done, except the ☐ items)
1. ✅ **P1-1** Shared scan worker pool (`sx-work-NN`, bounded queue,
   caller-runs when busy) and cost-based DOP (SYS-01-010/006, 11-008 partial);
   report 2026-11-26-scan-pool.
2. ✅ **P1-2** Thread inventory and naming (SYS-03-014/015):
   - all engine threads are `sx-*` and registered;
   - the thread plan is validated against `2 × cpus + 32`;
   - a bounded `sx-blk` pool replaces `spawn_blocking`;
   - `GET /api/v1/admin/threads` and `strata_threads` metrics.
3. ✅ **P1-3** (read path) `IoEngine` trait with a portable backend and the `sim` fault
   backend (SYS-04-001/002); fd budget and LRU (SYS-02-037). Done for reads
   (ADR-0027). ✅ **P1-3b** writes (segment writer, WAL, manifest, backup)
   and WAL replay routed; write-fault tests (report 2026-11-26-io-write-path).
   ✅ in-flight bounds (SYS-04-008): see P1-8. ☐ io_uring backend (Linux).
   ✅ **P1-3c** Compaction write throttle (SYS-04-022, ADR-0059):
   - a token bucket paces background rewrites in 1 MiB chunks;
   - automatic = 50% of the flush-measured device bandwidth, ×4 when
     the foreground is idle, live via
     `PUT /api/v1/admin/compaction/throttle`;
   - the pacing stops when foreground work waits for the manifest lock,
     or at close;
   - `stats()` no longer waits for the manifest lock.
   ◐ CPU and read budgets for compaction (SYS-01-021 PARTIAL, ADR-0071): off by
   default. ☐ `sync_file_range` (SYS-04-021).
   ✅ **P1-3d** Per-device I/O latency (SYS-04-023, ADR-0061):
   - read, write and flush histograms per device:
     `strata_io_latency_seconds{device,op}`;
   - device health also degrades on data-device read p99 above 10× its
     baseline (floored at 1 ms) for 30 s (SYS-04-024; no placement, since
     there is one data directory).
4. ✅ **P1-4** `strata doctor host` VIII.2 checklist (SYS-02-*), including
   raising RLIMIT_NOFILE (SYS-02-036).
   ✅ **P1-4b** Effective cgroup v2 limits (SYS-02-027/028, ADR-0057):
   pools, thread budget and default parallelism from
   `min(affinity, cpuset, floor(cpu.max))` over the cgroup and its
   ancestors; memory budget from `min(memory.max, memory.high)`;
   `strata_cgroup_cpu_throttled_seconds_total`; throttled intervals count
   as saturated in admission. Live Linux container evidence (report
   2026-12-04-cgroup-cpu-limits). ☐ `io.max` sizing; PSI `poll()`
   triggers (SYS-02-030); resize on a live limit change.
5. ✅ **P1-5** Adaptive group-commit delay (SYS-07-004) and `strata doctor
   storage` (SYS-07-008); report 2026-11-26-adaptive-group-commit.
6. ✅ **A0-1** Layer check `scripts/check_layers.py` + `docs/architecture/layers.toml`
   in check.sh and CI (ARCH-01-001/002); `ScanSource` seam in
   `stratadb_storage::scan`, column types in `stratadb_schema::column`,
   query crate no longer depends on the segment crate (ARCH-01-003,
   ARCH-11-001 partial); ADR-0028, report 2026-11-26-scan-source-seam.
   ☐ Split `stratadb-query` into exec (L3) and sql/planner (L4) crates once a
   binder/optimizer exists; standalone L1 microbenchmarks (ARCH-01-004).
7. ✅ **A0-2** `system.query_log` (tenant-scoped, second engine, bounded
   non-blocking recording), fingerprints, per-query CPU time, timing headers
   (SYS-01-007, SYS-11-006, SYS-13-009); ADR-0029.
   ◐ Per-operator est/actual rows (SYS-12-004): filter and aggregation only
   (ADR-0049). ☐ Cluster-admin cross-tenant view; fingerprint from the
   parser's tokens.
8. ✅ **P1-6** Memory accounting hierarchy (ADR-0030):
   - the process budget (0.80 of the cgroup or physical limit) splits into
     control, ingest, cache, background and query regions; the query pool
     has tenant and query nodes;
   - reservations go leaf to root, through batched per-worker accountants;
   - column batches are reserved before reads, and ingest before the WAL
     append; compaction is deferred when memory is full;
   - `MEMORY_LIMIT_EXCEEDED` names the path and top 5 consumers, with
     tenants redacted; queries can wait for memory;
   - RSS is compared with tracked memory every 10 s;
   - `/api/v1/admin/memory` and the `strata_memory_*` metrics.
   Report 2026-11-26-memory-accounting (no measurable cost).
   ✅ **P1-6b** Elastic cache pool (SYS-05-008, 02-029; ADR-0058):
   - the column, partial and result caches shrink by the shortfall when
     a reservation fails at the process budget, never below
     `cache_min`;
   - the query pool borrows the cache region above that minimum;
   - under cgroup memory pressure (working set ≥ 90% of the limit, or
     PSI) the caches drop to the minimum, and regrow in ⅛ steps after 3
     calm seconds.
   Report 2026-12-05-elastic-cache-pool.
   ◐ Spill (SYS-05-019..022 PARTIAL, ADR-0066). ☐ Evictable index filters;
   accounting for the control region; flush-buffer reservations; PSI
   `poll()` triggers (SYS-02-030).
9. ✅ **P1-7** Columnar WAL payload (ADR-0031):
   - WAL v3 adds record types 3–4, with columnar batch v1: the tenant once,
     delta timestamps, dictionaries, LZ4 at 16 KiB and above;
   - `[storage] wal_format_version = 2` gives a rollback window;
   - fixtures `wal-v3` and `storage-wal-v3`, format docs, fuzzing;
   - `strata_wal_bytes_total`.
   Report 2026-11-26-columnar-wal: 3.3× fewer WAL bytes per event, +19%
   ingest CPU (LZ4), replay slightly faster.
   ✅ Decode straight into a columnar memtable: done in A1-1 (ADR-0033).
10. ✅ **P1-8** (ADR-0032):
    - a single fsync in flight per WAL (SYS-07-005): a rotation-during-sync
      bug was found and fixed;
    - wake-up designs measured, parking_lot kept, `strata_wal_commit_wake_seconds`
      added (SYS-07-006 partial);
    - a per-device in-flight I/O gate, `io_max_inflight_per_device`
      (SYS-04-008).
    Report 2026-11-26-commit-wakeup-and-inflight.
    ☐ Futex-word wake-ups with decoupled leader election, measured on HW-REF-1;
    a device default derived from measured saturation queue depth.

**Phase 10 is complete except the items marked ☐ above.**

### Phase 11: A1 + P2 (in order)
1. ✅ **A1-1** Columnar memtable (ADR-0033):
   - column chunks (64 → 65,536 rows), a published row count per tenant
     (Release/Acquire, whole batches), and snapshots at O(chunks);
   - zone-map pruning of memtable chunks, an O(1) freeze, and WAL replay
     straight into columns (ARCH-02-012/013/014, ARCH-04-002 partial,
     SYS-07-002 now implemented);
   - report 2026-11-27-columnar-memtable: 3.1–3.2× on time/severity filters
     over unflushed rows.
   - parts per batch, shared with queries, and flush straight from them
     (2026-12-26).
   - batches below 64 rows share blocks of row slots (2026-12-26).
   ☐ Bloom/key filters per chunk.
2. ✅ **A1-2** Typed string columns and selection vectors (ADR-0034):
   - `StrColumn` (plain text, offsets and validity; or dictionary plus
     codes; shared immutable buffers);
   - dictionary filter and group-key kernels, plus pre-encoded severity
     keys;
   - per-chunk selections (dense or indices) and a global `count(*)` fast
     path;
   - report 2026-11-27-typed-columns-selection: standard 1.18×, memtable
     1.11×, GROUP BY severity 2.9×.
   ☐ Typed numeric and value columns with null bitmaps, and a vector pool;
   dictionary-encoded memtable strings; caching dictionary truth tables per
   batch.
3. ✅ **A1-3** State-machine metrics (ADR-0035):
   - `stratadb_common::state`: the eight IX.22 machines as spec tables,
     checked against the spec text by a test; `Tracker` with illegal-edge
     detection; `strata_state_seconds`, `strata_state_entities`,
     `strata_state_illegal_transitions_total` in `/metrics`;
   - query and insert lifecycles in the server; WAL segment and merge-task
     lifecycles in storage; server, table and device lifecycles (device
     health from WAL fsync p99 windows); `/api/v1/ready` reports the state;
   - ARCH-22-001/007/008 IMPLEMENTED, 002/003/004/006 PARTIAL, 005
     DEFERRED.
   ☐ Connection lifecycle (needs connection-level sessions); insert
   `FLUSHED`; merge pause/cancel.
4. **P2** (in order):
   1. ✅ **P2-1** Workload classes, fair scan scheduling and admission
      (ADR-0036):
      - `FairQueue`: stride scheduling over CPU per class, then tenant, then
        FIFO, with aging;
      - the scan pool runs morsel-sized steps through it, with per-class
        pool caps; lower-class callers lend to or yield to higher classes;
      - server admission: per-class slots, a bounded queue with timeout and
        position, memory and PSI gates, `TOO_MANY_QUERIES` /
        `SERVER_OVERLOADED` refusals with `retry_after_ms`, demotion at 2×
        the budget, AIMD on batch slots, `/admin/workload` and
        `strata_workload_*`;
      - SYS-11-003/004/005 IMPLEMENTED; 11-001/010 PARTIAL;
      - report 2026-11-27-workload-classes: no overhead, and no measurable
        latency gain in the embedded mixed benchmark.
      ☐ Background minimum share (SYS-11-002); an HTTP mixed-load
      benchmark; yielding in sequential scans.
   2. ✅ **P2-2** Hash-table family, first part (ADR-0037):
      - global `count`/`min`/`max(event_time)` answered from segment and
        window metadata, including covering time filters and exact
        per-segment severity counts (09-006/007 IMPLEMENTED);
      - dense aggregation on dictionary/byte codes (09-008 IMPLEMENTED);
      - growth reserved before allocation, and memory charged by
        capacity (09-002 PARTIAL);
      - EXPLAIN ANALYZE hash-table line (09-011 PARTIAL);
      - report 2026-11-27-hash-aggregation: q14 3.43 → 0.003 ms, GROUP BY
        severity 3.4–3.8×, high-cardinality GROUP BY 0.97–0.98×.
      ☐ TwoLevel tables (09-003), streaming aggregation (09-009),
      abandoning pre-aggregation (09-010), probe statistics, and
      dictionary-encoded memtable strings.
   3. ✅ **P2-3** String kernels and adaptive filters (ADR-0038):
      - `memmem` LIKE (08-014) and ASCII-folding ILIKE (08-015): about 20×
        on short rows;
      - adaptive conjunction order (08-019): about 6× less filter cost when
        an expensive predicate is written first;
      - constant folding and duplicate removal (08-018 PARTIAL);
      - lazy validity bitmaps and a no-null loop (08-011 PARTIAL);
      - std UTF-8 validation measured at 10–46 GB/s (08-016 PARTIAL).
      ☐ **End-to-end A/B on AC power** (the session ran on battery; the
      kernel numbers are in-process only); expression bytecode (08-017);
      selection bitmaps (08-005/006).
   4. ✅ **P2-4** Snapshot catalog (ADR-0039):
      - a lock-free published read view (`arc-swap`; 17-001);
      - per-tenant copy-on-write segment lists (17-002 PARTIAL);
      - `old_segments_lifetime`, default 8 min (17-004);
      - a snapshot registry with holders, `/api/v1/admin/snapshots`,
        retained-bytes metrics and a warning (17-005 PARTIAL);
      - snapshot cost flat at about 0.25 µs, against linear before (17-003
        PARTIAL).
      - a `system.snapshots` SQL table (17-005 IMPLEMENTED, ADR-0067).
      ☐ Persistent maps for huge single-tenant lists; a publish-rate
      benchmark.

### Phase 12: P3 (in order)
1. ✅ **P3-1** Ordered `ORDER BY event_time LIMIT` scans with early stop
   (14-004 IMPLEMENTED, ADR-0040).
2. ✅ **P3-2** Sharded LRU cache and plan cache (16-001 IMPLEMENTED, 16-004
   PARTIAL), with `/api/v1/admin/caches`.
3. ✅ **P3-3** `TCP_NODELAY` and keepalive on client connections (06-012
   IMPLEMENTED, 06-009 PARTIAL).
4. ✅ **P3-4** Estimated vs actual rows and a Q-error metric (12-004
   PARTIAL).
5. ▶ **Pending:** the end-to-end A/B on AC power with the machine otherwise
   idle (P2-3 + P2-4 + P3).
6. ✅ **P3-5** Decoded column cache (opt-in) with SLRU scan resistance,
   and shared column buffers (16-002 IMPLEMENTED, ADR-0042).
7. ✅ **StrataStudio** (ADR-0041): `apps/stratadb-studio`, a pgAdmin-style
   UI served by `strata-studio`. Its five requested server changes are
   done: `whoami`, `schema`, `queries`, the backup listing, and `page_size`
   ignored for aggregates.
8. ✅ **P3-6** Normalized-key sorts (14-001/002 IMPLEMENTED), sorted
   segment runs with a loser-tree merge, and a shared top-k bound (14-003,
   2.2–2.6× on top-k); exact numeric ORDER BY (ADR-0043).
9. ◐ **P3-7** Network and estimates.
   - ✅ The columnar JSON serializer (06-003 IMPLEMENTED, 587 MB/s per
     core, ADR-0044).
   - ◐ Streamed results with backpressure (06-002 PARTIAL): HTTP results
     with `"stream": true` (ADR-0047). Ingest streaming and the native
     protocol are open.
   - ☐ A columnar native protocol (06-001, 06-004, 06-005).
   - ◐ Cardinality estimation (12-003 PARTIAL, ADR-0049): per-segment
     HyperLogLog NDV, most common values and histograms (footer tag 5); a
     dampened estimator for filters and groups; per-operator q-errors
     (12-004); filter priors.
     - ✅ Group tables sized from `est_groups` (ADR-0055): no rehash; peak
       memory equal to growing; query CPU 0.93–1.20× (within noise),
       table build 1.8×.

     Open: correlated-column hints; memory admission from `est_groups`.
   - ◐ Approximate sketches (IV.66; ARCH-06-012 PARTIAL, ADR-0050):
     `approx_count_distinct(x)`, exact to 256 values, then HyperLogLog p=12
     (1.6%). Merges are deterministic, the memory is charged, and
     `distinct_estimated` is reported.
     - ✅ Arguments read in place, with dictionary hashes per code
       (ADR-0051, 1.6–3.7×).

     - ✅ `sum`/`avg`/`min`/`max` arguments in place, with one
       `update_ref` holding all aggregate semantics (ADR-0052, 1.7–3.9×).

     - ✅ Borrowed per-row evaluation: no attribute key per row, and
       predicates on borrowed operands (ADR-0053; evaluator 1.2–3.3×,
       computed keys and arguments 1.10–1.38×, other queries ≈ noise).

     - ✅ Top-k bound test on borrowed sort keys; only kept rows copy
       their keys (ADR-0054; top-k queries 1.6–2.1×).

     - ✅ `approx_quantile(x, q)`: exact to 256 values, then a DDSketch
       within 1% relative error; deterministic merges; estimates flagged
       (ADR-0056).

     - ✅ `approx_top_k(x, k)`: Space-Saving counters with stated errors
       (ADR-0065).

     - ✅ `count(DISTINCT x)`, exact; with `GROUP BY` it can continue on disk
       (ADR-0064, ADR-0066).

     Open:
     - recheck the 0.91–0.99× on the vectorized filter query (ADR-0053) on
       an idle machine;
     - one shared state for several quantiles of one column;
     - `uniq*` spellings;
     - weighted top-k; the set of one group larger than memory (Q-WEB-004).
   - ✅ Per-segment column statistics: pruning on every column
     (ARCH-08-007) and segment skipping against the top-k bound for any
     column key (14-003 IMPLEMENTED, ADR-0048).
10. ✅ **ARCH-09-002/003** Per-segment partial aggregate cache: repeated
    dashboards rescan only new and edge segments (ADR-0045).
11. ✅ **ARCH-09-001** Whole-query result cache: opt-in per query with a
    TTL, keyed by plan and snapshot identity (ADR-0046).
12. ✅ **StrataStudio workbench** (ADR-0060): a desktop-admin-tool layout
    (menu bar, Object Explorer, selection-following Dashboard, Properties,
    SQL, Statistics, Dependencies and Dependents tabs, and a Query Tool
    with Data Output, Messages and Explain).
    - The object browser uses `schema` and `whoami`.
    - New proxies: `whoami`, `schema` and `queries`, and the backup list
      and throttle admin views.
    - The UI was replaced on 2026-12-26 (item 16); the backend stays.

13. ✅ **Late materialization** (ADR-0063; SYS-04-019 and ARCH-03-009 PARTIAL):
    sources read in stages, strings read in place, coded `time_bucket` keys.
    ☐ Granules; one read of a map whose key is also in the filter; serving a key
    from a cached whole map.
14. ✅ **Work of 2026-12-26** on the write path: JSON and OTLP mapping from a tape,
    one pass for all index builders, verification without rows, flush from
    borrowed rows, flush priority over paced merges.
15. ☐ **Benchmark reports** for 13 and 14 (standard, memtable and ingest scenarios,
    also with one-row batches) on AC power and an idle machine. Until then no
    speed-up is claimed.
16. ✅ **StrataStudio after pgAdmin 4** (ADR-0062): one dock for all tabs,
    workspaces, object dialogs, a new Query Tool (scripts, completion, Explain
    diagram, Graph Visualiser, exact numbers), preferences with a shortcut editor,
    three themes, embedded fonts. A saved token stays with its server.
    ✅ Automated UI tests, without a JavaScript toolchain (ADR-0075).
    ☐ Firefox and Safari, Windows and Linux, a screen reader, touch,
    TLS servers through the UI; contrast of icons and field borders (WCAG 1.4.11).
    ✅ A unit, an image and a compose service for `strata-studio`: written, not run.
17. ✅ **Work of 2026-12-27** on the engine and the server:
    - StrataQL: `HAVING`, `DISTINCT`, `BETWEEN`, grouping by alias or position, error
      messages (ADR-0074); system tables (ADR-0067);
    - spilling for `GROUP BY` and `ORDER BY`, off by default (ADR-0066; SYS-05-019 to
      022 and 14-005 PARTIAL);
    - chunk loops for filters, group keys and aggregates (ADRs 0037, 0038, 0052, 0063);
    - planning in time proportional to the query, plans keyed by tokens (ADR-0040);
    - limits per client and certificate reload (ADR-0068); audit log rotation
      (ADR-0069); a new data key for old files (ADR-0070); ingest memory and fair
      idempotency keys (ADR-0073);
    - background work in bounded steps (ADR-0071); quick start (ADR-0072).
18. ☐ **Benchmark** the work of 2026-12-27 with clock times on a quiet machine; so far
    there are instruction counts only. Spilling first: it stays off until then.

### Open from the reviews of 2026-12-26
- ✅ OTLP copies tied to the memory budget; Parquet import through the tape (ADR-0073).
- ✅ Audit log: rotation, repair of a torn last line (ADR-0069).
- ✅ Limits per client for logins and connections; HTTP timeouts as settings (ADR-0068).
- ✅ A retention pass ends early for a due flush; index builders accounted (ADR-0071).
- ✅ Duplicate conditions in a filter found through an index of expressions.
- ✅ Power loss while flushes, merges, retention and backups overlap with writers
  (`storage/tests/power_cut.rs`).
- ✅ Backup destinations that are links refused before copying; `keys rotate-dek` for
  the query log (ADR-0070).
- ✅ `rows_materialized` in the query stats and `system.query_log`.
- ✅ `fuzz/Cargo.lock` regenerated.
- ☐ Tests for the memory reservation of the top-k stage, and a cost guard for
  queries over memtables filled by small batches.

### Open from the reviews of 2026-12-27
**Storage**
- ☐ A merge that streams, or a flush thread of its own; then a second size level and a
  manifest of deltas (ADR-0071).
- ☐ Rewrite an oversized segment into several outputs; skip a damaged segment in its
  own tenant's merges.
- ☐ Keep the idempotency keys of segments that retention drops whole (needs a change of
  the manifest format).
- ☐ Simulate a failed fsync followed by a restart and a power loss.
- ☐ Start-up on Linux and with a cold cache.
- ☐ Decide whether an existing empty directory stays allowed as a backup or restore
  destination (ADR-0010 promises it).

**Queries**
- ☐ Spilling: larger blocks or shorter block lists for small limits; more than one
  thread for reading back; kill a server in the middle of a spilling query.
- ☐ Merge the partial group tables of workers in parallel; no key buffer for two or
  more keys that are not all codes; one read of the key per column cache hit.
- ☐ `SELECT DISTINCT … LIMIT k` that stops after `k` groups; places in errors found
  after parsing.
- ☐ Check cancellation inside the merge of one large set.
- ☐ A cheaper matcher for `LIKE` patterns that mix `%` and `_`.

**Server and CI**
- ☐ Limit request bodies in transit by memory, not only by `max_connections`.
- ☐ `cargo audit` for `fuzz/Cargo.lock`; fail in CI, not skip, when Go, Python or the
  interop modules are missing.
- ☐ Fuzz the changed decoders with libFuzzer (long varints, short strings, tagged
  floats).
- ☐ Run the units, the images and the compose file once.

### Other open items
- ☐ Query 08: cheaper validation of raw group keys (UTF-8 checks dominate).
- ☐ `oom_score_adj` (SYS-02-034).
- ☐ OTLP interop with an OpenTelemetry Collector binary; serve traffic from the
  Docker image, the compose file and the systemd unit once.
- ☐ Longer seeded libFuzzer campaigns (at least 30 minutes per target).
