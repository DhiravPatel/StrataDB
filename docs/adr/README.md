# Architecture Decision Records

Every major decision (spec §4.4) has an ADR. An ADR is never edited to change
its decision; it is superseded by a new ADR. Status meanings:

- **Accepted** — implemented and backed by tests.
- **Accepted (provisional)** — implemented, but the spec requires benchmark
  evidence that has not been gathered yet; the decision is explicitly revisitable
  and the affected persistent formats are versioned.
- **Proposed** — direction agreed for planning; not implemented.
- **Deferred** — intentionally not decided until its phase begins.

| ADR | Title | Status |
|-----|-------|--------|
| [0001](0001-storage-format-strategy.md) | Storage format strategy (custom v1 vs Parquet) | Accepted (provisional) |
| [0002](0002-wal-record-format.md) | WAL record format and recovery policy | Accepted |
| [0003](0003-segment-layout.md) | Segment layout v1 | Accepted (provisional) |
| [0004](0004-timestamp-partitioning.md) | Timestamp partition strategy | Proposed |
| [0005](0005-index-architecture.md) | Index architecture | Accepted (Bloom) / Proposed (postings, inverted) |
| [0006](0006-query-engine.md) | Query engine integration (custom vs DataFusion) | Accepted (provisional) |
| [0007](0007-catalog-format.md) | Catalog / manifest format | Accepted |
| [0008](0008-schema-evolution.md) | Schema evolution and type conflicts | Accepted |
| [0009](0009-durability-modes.md) | Durability modes and acknowledgement semantics | Accepted |
| [0010](0010-backup-format.md) | Backup format and procedure | Accepted |
| [0011](0011-distributed-metadata.md) | Distributed metadata and consensus | Deferred |
| [0012](0012-replication.md) | Replication semantics | Deferred |
| [0013](0013-authn-authz.md) | Authentication and authorization | Accepted |
| [0014](0014-object-storage.md) | Object storage interface | Deferred |
| [0015](0015-compatibility-policy.md) | Compatibility and upgrade policy | Accepted |
| [0016](0016-license.md) | Project license | Proposed (owner sign-off required) |
| [0017](0017-concurrency-model.md) | Storage engine concurrency model | Accepted |
| [0018](0018-http-server.md) | HTTP server framework and execution model | Accepted |
| [0019](0019-idempotency.md) | Bounded durable idempotency | Accepted |
| [0020](0020-compaction-retention.md) | Compaction and retention | Accepted |
| [0021](0021-tls.md) | TLS for the HTTP listener | Accepted |
| [0022](0022-audit-log.md) | Tamper-evident audit log | Accepted |
| [0023](0023-pagination.md) | Stable keyset pagination for row queries | Accepted |
| [0024](0024-encryption-at-rest.md) | Encryption at rest | Accepted |
| [0025](0025-parquet-import-export.md) | Parquet import/export (CLI) | Accepted |
| [0026](0026-performance-architecture-adoption.md) | Adopting spec Parts IV–IX: phase plan, conflicts, hardware honesty | Accepted |
| [0027](0027-io-engine.md) | Storage I/O engine (pread + sim backends), segment file cache under a descriptor budget | Accepted (read and write paths) |
| [0028](0028-layering-and-scan-source.md) | Mechanical layer check; ScanSource seam between storage and executor | Accepted |
| [0029](0029-query-log.md) | `system.query_log`, query fingerprints, per-query CPU time | Accepted |
| [0030](0030-memory-accounting.md) | Memory accounting hierarchy: budget, regions, tenant/query trackers, RSS gap | Accepted |
| [0031](0031-columnar-wal.md) | WAL v3: columnar, LZ4-compressed batch payloads; v2 rollback window | Accepted |
| [0032](0032-commit-wakeups-and-inflight-io.md) | One fsync per WAL; group-commit wake-up measured (parking_lot kept); per-device in-flight I/O bound | Accepted |
| [0033](0033-columnar-memtable.md) | Columnar memtable: column chunks, published row counts, zone maps, O(1) freeze, replay into columns; since 2026-12-26 write-once parts instead of cells: shared column vectors for batches of 256 rows on, shared blocks of rows below 64 | Accepted |
| [0034](0034-typed-string-columns-and-selections.md) | Typed string columns (plain/dictionary), dictionary filter and group-key kernels, selection vectors, count fast path | Accepted |
| [0035](0035-state-machine-metrics.md) | Spec IX.22 state machines: generic tracker, `strata_state_*` metrics, spec-conformance test, device health monitor | Accepted |
| [0048](0048-segment-column-statistics.md) | Per-segment column statistics (footer tag 4): pruning on every column, top-k segment skipping, sound under f64 and prefix truncation | Accepted |
| [0075](0075-studio-ui-tests-and-packaging.md) | StrataStudio's interface tested in a headless Chrome driven by a standard-library Python script, with accessibility checks; the dashboard's Errors count invalid queries, timeouts and internal errors; systemd unit, image and compose service for the studio (written, not run) | Accepted |
| [0074](0074-strataql-having-distinct-between-and-messages.md) | StrataQL: `GROUP BY` alias or position, `HAVING`, `SELECT DISTINCT`, `[NOT] BETWEEN`; error messages with place, expectation and suggestion | Accepted |
| [0073](0073-ingest-memory-and-fairness.md) | Ingest requests reserve body, decompressed body and events in the ingest region before they are allocated and until the commit; one table of status codes for refusals; tenants share the idempotency keys fairly, window and number configurable | Accepted |
| [0072](0072-quick-start.md) | Quick start: a mark of a clean shutdown in `LOCK` saves the next open its recovery fsyncs; one read per small segment; segments opened and WAL records decoded by up to 8 threads | Accepted |
| [0071](0071-bounded-background-work.md) | Background work in bounded steps: retention drops expired segments by manifest commit alone and rewrites the others one by one, tenants in turn, pausing for flushes; merge groups cut to the background memory region; index builder memory accounted; optional read and CPU budgets paid between rewrites without a lock | Accepted |
| [0070](0070-moving-to-a-new-data-key.md) | Moving a database to a new data key: `keys rewrite` copies segments byte for byte, removal of unused keys, rotations over the database and its query log; where backups may go, checking a backup without its key | Accepted |
| [0069](0069-audit-log-rotation-and-repair.md) | Audit log rotation by size or age with one hash chain through all files; a torn end is moved aside and recorded; `audit-show`; audit log format 2 once rotated | Accepted |
| [0068](0068-client-limits.md) | Limits per client address (connections, TLS handshakes, failed logins), configurable time limits with a progress-based stall limit, credentials checked before the body, certificate reload; `X-Forwarded-For` only from trusted proxies | Accepted |
| [0067](0067-system-tables.md) | System tables built for a query: `Table` lists all tables, `ColumnRef::Field` for their columns, rows in an in-memory `ScanSource`; server-wide tables need the permission of their endpoint; never cached | Accepted |
| [0066](0066-spilling-to-disk.md) | `GROUP BY` and `ORDER BY` over their memory limit continue in temporary files: groups held stay in memory, rows of other groups are partitioned on disk and replayed in scan order, so results are those in memory; external merge sort | Accepted; off by default until it has been benchmarked |
| [0065](0065-approx-top-k.md) | `approx_top_k(x, k)`: Space-Saving counters with stated errors, exact up to max(1024, 4k) values per group; results independent of threads and caches | Accepted |
| [0064](0064-count-distinct.md) | `count(DISTINCT x)`: exact, holding the values within the query's memory limit | Accepted |
| [0063](0063-late-materialization.md) | Late materialization: a source is read in stages (filter columns, first sort key, the rest) through `ScanSource::read_with`; a hint only allows skipping, a chunk that is read is validated in full; string columns read in place; `time_bucket` keys coded per batch | Accepted |
| [0062](0062-studio-pgadmin-parity.md) | StrataStudio looks and works like pgAdmin 4: dock, workspaces, dialogs, Query Tool, three themes and forced colours; embedded Roboto (Apache 2.0) and Source Code Pro (OFL 1.1), own icons; disabled controls with reasons, numbers with all digits; the list of deliberate differences | Accepted |
| [0061](0061-per-device-io-latency.md) | Per-device read/write/flush latency histograms in the I/O engine's device gates (`strata_io_latency_seconds{device,op}`, devices named from /sys/dev/block, bounded); device health adds data-device read p99 at 10× a 1 ms-floored baseline for 30 s, reason in `/ready` | Accepted |
| [0060](0060-studio-workbench-layout.md) | StrataStudio workbench in the layout of desktop database admin tools: menu bar, Object Explorer tree (schema/whoami-driven, context menus), selection-following Dashboard/Properties/SQL/Statistics/Dependencies tabs, Query Tool with Data Output/Messages/Explain and status bar, graph dashboard; own code, icons and branding | Accepted |
| [0059](0059-compaction-write-throttle.md) | Compaction write throttle: token bucket over background rewrite writes (1 MiB chunks), automatic rate 50% of the flush-measured device bandwidth with an idle ×4 boost, live setting; pacing stops when an automatic flush is due, when foreground work waits for the manifest lock, or at close; `async` WAL sync on its own thread; `stats()` never waits for the manifest lock | Accepted |
| [0058](0058-elastic-cache-pool.md) | Elastic cache pool: column/partial/result caches shrink by the shortfall when a reservation fails at the process budget (never below `cache_min`), the query pool borrows the rest; under cgroup pressure (working set `memory.current − inactive_file`, or PSI) caches drop to the minimum and regrow in ⅛ steps | Accepted |
| [0057](0057-cgroup-effective-limits.md) | Thread pools, thread budget, default parallelism and memory budget sized from the cgroup v2 effective limits (tightest ancestor; `floor(cpu.max)`, cpuset, affinity; `min(memory.max, memory.high)`); `cpu.stat` throttling exported and fed to admission; `io.max` reported | Accepted |
| [0056](0056-approx-quantile.md) | `approx_quantile(x, q)`: exact to 256 values, then a DDSketch within 1% relative error (≤ 2,048 bins per sign); deterministic merges (parallel = cached = sequential, bit for bit); estimates and folds flagged | Accepted |
| [0055](0055-group-table-presizing.md) | Group tables sized from `est_groups`: arrays reserved to the power of two growth reaches (a low estimate never costs memory), charged via `try_set_usage`, capped at ⅛ of the limit; sequential table and partials, not the merge destination | Accepted |
| [0054](0054-topk-keys-in-place.md) | Top-k bound test reads sort keys in place (`args::sort_cmp` over `ArgRef`, one `sort_cmp_vals` order); only kept rows copy keys; 1.6–2.1× on top-k queries | Accepted |
| [0053](0053-borrowed-row-evaluation.md) | Borrowed per-row evaluation: attribute columns looked up by `(scope, &str)`, `datum_ref`/`eval_ref` over `ArgRef`, predicates on borrowed operands; verified against the old evaluator kept in tests | Accepted |
| [0052](0052-value-aggregates-in-place.md) | `sum`/`avg`/`min`/`max` arguments borrowed in place (min/max clone only on replace); one `update_ref` defines all aggregate semantics; 1.7–3.9× | Accepted |
| [0051](0051-aggregate-arguments-in-place.md) | `count(x)` / `approx_count_distinct(x)` arguments read in place per batch (dictionary hashes cached per code); 1.6–3.7× faster, identical results, `enable_arg_refs` switch | Accepted |
| [0050](0050-approx-count-distinct.md) | `approx_count_distinct(x)`: exact up to 256 values, then HyperLogLog p=12 (1.6%); deterministic merges, sketch memory charged, `distinct_estimated` metadata | Accepted |
| [0049](0049-cardinality-estimation.md) | Cardinality estimation (footer tag 5): HyperLogLog NDV, most common values, equi-depth histograms per segment; dampened estimator, per-operator q-errors, filter priors | Accepted |
| [0047](0047-streamed-query-results.md) | Streamed query results: 4096-row blocks, 16-block bounded queue with backpressure, status kept until the first block, partial/error tail, disconnect cancels | Accepted |
| [0046](0046-query-result-cache.md) | Whole-query result cache: plan text + snapshot identity key, default off, per-query opt-in with TTL | Accepted |
| [0045](0045-partial-aggregate-cache.md) | Per-segment partial aggregate cache keyed by query shape, covered time window and segment identity; exact merge on hit | Accepted |
| [0044](0044-columnar-json-serializer.md) | Columnar JSON result serializer (per-column blocks, itoa/zmij, byte-identical to serde_json), encoded on the blocking pool, exact-length chunked body | Accepted |
| [0043](0043-normalized-key-sort-and-topk-bound.md) | Normalized-key sort (radix/pdqsort over a permutation), per-segment sorted runs merged by a loser tree, shared top-k bound; exact numeric ORDER BY | Accepted |
| [0042](0042-column-cache-and-studio-endpoints.md) | Decoded column cache with SLRU scan resistance and shared column buffers; whoami/schema/queries/backup-list endpoints for StrataStudio | Accepted |
| [0041](0041-strata-studio.md) | StrataStudio: pgAdmin-style web UI as a separate proxying binary with an embedded no-build-step UI | Accepted |
| [0040](0040-ordered-scans-plan-cache-network.md) | Ordered `ORDER BY event_time LIMIT` scans with early stop, sharded plan cache, TCP_NODELAY/keepalive, estimate Q-error | Accepted |
| [0039](0039-snapshot-catalog.md) | Snapshot catalog: arc-swap published read view, per-tenant copy-on-write segment lists, old segment lifetime, snapshot registry and `/admin/snapshots` | Accepted |
| [0038](0038-string-kernels-and-adaptive-filters.md) | SIMD substring search (memmem) and ASCII-folding ILIKE, adaptive conjunction order, constant folding, no-null string columns, std UTF-8 validation measured | Accepted |
| [0037](0037-metadata-aggregates-and-code-aggregation.md) | Aggregates answered from source metadata, dense aggregation on dictionary/byte codes, group-table growth reserved before allocation and reported in EXPLAIN ANALYZE | Accepted |
| [0036](0036-workload-classes-and-admission.md) | Workload classes, `FairQueue` (class/tenant/FIFO stride scheduling), morsel-stepped scan pool, admission with queue/refusals/demotion/AIMD | Accepted |
