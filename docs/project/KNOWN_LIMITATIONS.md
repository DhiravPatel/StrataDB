# Known limitations (current state, 0.0.1)

## Not implemented
- Encryption at rest (ADR-0024) uses a key *file* provider only (no KMS/HSM
  integration yet); rotation is offline (CLI, server stopped); the token store
  and audit log are not encrypted (no event data); one extra WAL segment per
  process start when encrypted; encryption cannot be disabled once enabled.
  After an interrupted `rotate-kek` the server does not start until the command is
  repeated. `keys rewrite --remove-old-keys` (ADR-0070) keeps every older key while a
  file needs one or does not tell which, or a symbolic link lies in `wal/`,
  `segments/` or `quarantine/`; files moved out of the data directory are not seen.
- HTTP server (`strata-server`) has API-token auth, TLS (rustls), and an audit
  log. No mTLS, no gRPC;
  SDKs are synchronous/blocking (Go uses contexts) and not published to a
  package registry.
- HTTP limits per client (ADR-0068) do not apply to loopback and trusted proxies. An
  attacker with many addresses can still use all connections and the 50 audit
  records per second. All users behind one address, or behind a proxy that is not
  listed, count as one client. The stall limit for slow readers was measured on
  macOS only. A refused client that stays connected can delay a shutdown by 10 s.
- Audit log (ADR-0022, ADR-0069):
  - Records removed from the end are only detected against a `last_seq` and
    `last_hash` noted elsewhere. An end that is cut or overwritten with zeros looks
    like a crash: it is moved aside and reported.
  - Removing old files (`keep_files`, `keep_days`; off by default) also removes the
    evidence in them.
  - A crash can lose about a second of failed-login and denial records. A power loss
    during a flood of them can make verification report an altered log.
  - An idle server does not rotate. A reader that runs during a repair can report a
    torn end that is gone; run it again.
- In the Rust and Python SDKs a custom CA replaces the default roots; in Go it
  adds to them.
- Deployment files: CI builds the server's image and checks its user and
  `strata-server --version`. Serving traffic, TLS and the health check in a
  container, the compose file and the systemd units have never been run. The unit,
  image and compose service of StrataStudio (ADR-0075) have not been run at all; CI
  is set up to build the image and ask it for a session over TLS.
- Permissions: `schema.read`, `schema.write`, `index.manage`, `backup.restore`,
  `user.manage` and `security.audit` can be granted, but no route checks them;
  tokens and the audit log are managed from the command line only.
  `cluster.read`, `cluster.admin` and `backup.create` act on the whole server,
  although every token belongs to one tenant (a backup holds all tenants' data).
- OTLP: HTTP with protobuf or JSON (no gRPC transport); interop-tested with the official
  OpenTelemetry Go exporter, not with a Collector binary. Resource and scope
  fields are copied into every record; the copies are reserved in the ingest region
  first (ADR-0073).
- Request bodies are received before memory is reserved for them, though only after
  the token was checked: at most `max_body_bytes` each, bounded by `max_connections`.
- Per-tenant rate buckets are in memory (they reset on restart).
- Logs are JSON on stderr; no OpenTelemetry trace export yet.
- Compaction is single-threaded with a simple size-tiered policy: it merges
  segments under 16 MiB up to about 64 MiB, one group per tenant per pass;
  anything of 16 MiB or more is never merged again. A tenant that stores 1 GiB per
  day has 5,800–23,400 segments after a year (computed, not measured); every start
  opens each of them (ADR-0071). A damaged small segment makes the merges of its own
  tenant fail.
- Retention is applied periodically (default 60 s) at segment granularity; expired
  rows stay queryable until the next run. Age in whole days is the only way to
  delete data: there is no per-row delete, no update and no way to drop a tenant.
- A segment with some expired rows that needs more memory than the background region
  is not rewritten: these rows stay, and can be queried, until all its rows are
  expired (`stratadb_maintenance_deferred_memory_total`; raise `merge_memory_ratio`). A segment
  at the edge of the retention period is rewritten at every pass that finds expired
  rows in it (ADR-0071).
- Backups are full (no incremental), encrypted only when the database is
  (ADR-0024), and must be copied to another
  failure domain by the operator. Restore is offline only. They hold segments,
  the manifest and the keyring, not the API tokens, the audit log or the query log.
  A destination that is an empty mount point is not detected before copying (read
  from the code, not tried).
- Indexes: footer statistics + per-segment Bloom filters for id fields and
  selected string attributes; trigram filters prune `LIKE`/`ILIKE` segments
  (literal runs ≥ 3 characters, top-level conjuncts only). No exact-match
  postings (deferred: no row groups) and no token/phrase/prefix search
  operators. Changing Bloom or ngram settings affects only new segments.
- Idempotency is bounded (24 h / 100 000 keys by default, configurable); retries
  outside that bound, or without a key, are at-least-once. Tenants share the keys
  fairly (ADR-0073). Keys of batches whose rows have all expired are lost at the next
  restart. After the clock was set back, a restart can forget keys that were
  remembered beyond a tenant's share. The index is not in the memory tree.
- Disk reserve (512 MiB / 2 %) pauses writes before the volume fills; if
  the disk fills anyway (e.g. another process), a WAL write error still puts
  the engine into the failed state (restart required).
- Format upgrades (`strata upgrade`) cannot be rolled back except by restoring a backup.

- State machines (ADR-0035): the `connection` machine is exported but not
  driven, since HTTP authenticates per request. Insert `FLUSHED`, merge
  `PAUSED`/`CANCELLED`, WAL `RECYCLED` and table DDL states are never
  entered. The spec tables have no `DEGRADED → DRAINING`, `UNKNOWN →
  FAILED` (device) or `RECEIVED → REJECTED` (insert) edges. A degraded server
  therefore stops from `DEGRADED`, and undecodable or quota-rejected inserts
  are not tracked. Device health is for one device (the data directory),
  judged from WAL fsync latency and that device's read latency (ADR-0061).

- Workload classes (ADR-0036):
  - **What is scheduled:** fair scheduling covers scan-pool morsels, and
    query threads that lend to or yield to higher classes. Sequential scans
    and work outside the pool (merge, ingest) are not scheduled. There is no
    background minimum share (SYS-11-002).
  - **Admission inputs:** PSI-based overload refusal works only on Linux,
    and admission does not budget estimated CPU.
  - **Measured effect:** in the embedded mixed benchmark on a 10-core
    laptop, classes give no measurable interactive-latency gain.

- Aggregation (ADR-0037):
  - **Metadata answers:** only global `count`/`min`/`max(event_time)` with
    time or canonical-severity filters are answered from metadata.
    `GROUP BY severity` is not, because of the first-seen output order.
    Memtable windows have no severity counts.
  - **Dense aggregation:** it needs dictionary or byte keys. In the memtable
    only `service` and `severity_text` have dictionaries, up to 64 values
    per window.
  - **Hash tables:** there are no two-level tables, no streaming
    aggregation, and no probe-length statistics.

- String kernels (ADR-0038):
  - **Fast paths:** only literal patterns (`x`, `x%`, `%x`, `%x%`) have
    them; patterns with `_` or inner `%` use the general matcher. ILIKE is
    fast only for ASCII literals on ASCII text.
  - **Filters:** they compile to a node tree, not bytecode.
  - **Unverified:** the query-level gains, pending an A/B on AC power.

- Snapshots (ADR-0039):
  - **Deletion delay:** replaced segment files stay on disk for
    `old_segments_lifetime` (8 min by default) after their last reader, so
    disk is freed later than before.
  - **Large tenants:** segment lists are per-tenant vectors, so very large
    single tenants copy their list on publish while a snapshot holds it.

- P3 (ADR-0040):
  - **Ordered scans:** they need a LIMIT, no pagination and no aggregation,
    and a first ORDER BY key with per-segment statistics (ADR-0048):
    `event_time`, `ingest_time`, `service`, `severity_text`, `body`, the ids,
    or an attribute or resource key. `severity`, `severity_number` and
    computed keys do not qualify.
  - **Plan cache:** queries that differ in a literal are planned separately.
  - **Q-error:** per query for the scan; per operator only for the filter
    and the aggregation (ADR-0049). It is high by design for queries that
    `LIMIT` stops early.
  - **Wire protocol:** there is no native or columnar protocol.

- Column statistics (ADR-0048):
  - **Granule:** the segment; there are no per-block zone maps inside a
    segment.
  - **Numbers:** strict comparisons are never pruned at the exact bound,
    because rounding to `f64` makes that unsound.
  - **Older segments:** they need `strata indexes rebuild` to get statistics.
  - **Memtable windows:** only `event_time` bounds them.
- `approx_count_distinct` (ADR-0050):
  - **Exactness:** exact only up to 256 distinct values per group. Above
    that, the error is ≈ 1.6% standard and up to about 3% in tests.
    `stats.distinct_estimated` tells which case applies.
  - **Large integers:** beyond 2^53 they are hashed as `f64`, so neighbouring
    64-bit ids count as one. Use `count(DISTINCT x)` for them.
  - **Computed arguments:** aggregates over columns read them in place
    (ADR-0051/0052). Computed arguments (`time_bucket(...)`, comparisons)
    still evaluate per row, on borrowed operands since ADR-0053. Top-k sort keys are read
    in place for the bound test (ADR-0054); kept rows still copy theirs.
  - **Missing:** no `uniq`/`uniqHLL12`/`uniqTheta` spellings.
  - **Not from metadata:** never answered from segment metadata.
- `count(DISTINCT x)` (ADR-0064):
  - **Memory:** it holds every value: nearly 200 bytes for a group with one short
    string. With spilling on, a query with `GROUP BY` can continue on disk, but the
    set of one group must fit in memory.
  - **Missing:** one expression only, no `DISTINCT` in other aggregates, never
    answered from metadata.
  - **Cancellation** is not checked inside the merge of one very large set.
- `approx_top_k` (ADR-0065):
  - An estimate can change within its bounds after a flush or compaction.
  - No weights. Segments are read in waves of 4 per worker; what that costs with
    real parallelism was not measured.
- Cardinality estimation (ADR-0049):
  - **Consumers:** estimates are reported (EXPLAIN, stats, query log,
    metrics), seed the filter's initial conjunct order, and size group
    tables (ADR-0055). There is no memory admission by `est_groups`, and no
    joins to order.
- `approx_quantile` (ADR-0056):
  - **Accuracy:** exact up to 256 values per group, then within 1%
    relative error. That bound is lost for the smallest magnitudes when
    one sign's values span more than about 5.6·10¹⁷; `stats.quantile_folded`
    counts those results.
  - **Definition:** no interpolation: the lower position ⌊q·(n − 1)⌋.
  - **Inputs:** numbers only. Timestamps are rejected; store durations as
    numbers.
  - **Memory:** each call keeps its own state (p50 + p99 of one column =
    two states), up to 32 KiB each.
- Group-table presizing (ADR-0055):
  - **Merge destination:** with workers, the table that partials merge
    into still grows by doubling. Presizing it before the scan raised the
    peak by 16–56%.
  - **Key arena:** not reserved.
  - **High estimates:** an estimate far above the truth can waste up to ⅛
    of the query limit per table.
  - **Speed:** the query-level CPU gain is small (0.93–1.20×, within this
    machine's noise). The table build itself is about 1.8× faster.
  - **Not estimated:** `LIKE` (fixed 0.1), comparisons between two
    columns, string ranges, and keys beyond the 64 most frequent attribute
    and resource keys per segment. Group keys other than columns,
    `severity` and `time_bucket(event_time)` give no group estimate.
  - **Correlation:** dampened (`s1 · s2^½ · …`), not measured; no
    correlated-column hints can be declared.
  - **Cost:** sketches add a median ≈ 15% of flush wall time (+4% to +32%
    over six runs on a loaded laptop on battery). Turn them off with
    `[storage] column_sketches = false`. Estimation costs about 0.5–0.8 µs
    per scanned segment per query (warm).
  - **Memory:** decoded distributions (≈ 11 KB per 20,000-row segment in
    the A/B) stay with the open segment, charged to the cache region.
  - **Older segments:** they need `strata indexes rebuild`; until then their
    rows use table-wide averages (`est_coverage` < 1).
- Streamed results (ADR-0047):
  - **Opt-in:** it needs `"stream": true` per request.
  - **Late errors:** an error after rows were sent cannot change the 200
    status, so clients must check `partial`.
  - **Not streamed:** paginated queries and ingest bodies.
  - **Sorted and aggregate queries:** they stream only after computing
    their whole result.
- Result cache (ADR-0046):
  - **Opt-in:** both the server and each request must enable it.
  - **Not cached:** paginated queries.
  - **Conservative misses:** any write or flush to the tenant misses, even
    when the answer would be the same.
- Partial aggregate cache (ADR-0045):
  - **Opt-in:** it is off by default.
  - **Scope:** aggregates only; memtable windows are always rescanned.
- Query responses (ADR-0044):
  - **Built whole by default:** without `"stream": true` (ADR-0047, above),
    peak memory holds the result rows and their JSON, bounded by
    `max_query_rows`. The row limit is then checked only after the scan.
- Sorting (ADR-0043):
  - **Bounded results:** by `max_result_rows`, also with spilling.
  - **Granule skipping:** the top-k bound skips rows, not granules, for
    keys other than `event_time`.
  - **Group top-k:** only ranking by one count is done without comparing groups.
  - **Small sorts:** normalized sorts of fewer than 4,096 rows that keep
    half of them measured 0.87× on integer keys.
- Spilling to disk (ADR-0066):
  - **Off by default.** How fast a query is that spills was never measured.
  - **Not covered:** aggregation without `GROUP BY`, rows without `ORDER BY`, and one
    batch of columns or one group that does not fit in memory.
  - **One thread** reads the partitions back and does the last merge.
  - **Small limits:** the lists of blocks count as memory, so a query with a small
    limit and many workers can fail, not retryably, long before the disk limit (seen
    at 900 KiB with 4 workers).
  - A server killed during a spilling query was not tried; the crash test kills a
    process that writes through the engine's spill area.
- System tables (ADR-0067):
  - `labels` of `system.metrics` is text, not a map; use `LIKE`.
  - `git_commit` is NULL unless `STRATADB_GIT_COMMIT` was set for the build. The
    allocator is not named.
  - Pages over `system.snapshots`, `system.metrics` and `system.workload_stats` can
    repeat or skip a row when rows come or go between pages.
  - `EXPLAIN` of a built table still speaks of segments and memtable rows.
  - Segment ids and sequence numbers in `system.parts` are counters of the whole
    server, so gaps hint at the activity of other tenants.
- Column cache and StrataStudio (ADR-0041, ADR-0042):
  - **Column cache:** it is off by default and needs `[storage]
    column_cache_bytes`. Shredded keys and projected map reads are not
    cached.
  - **StrataStudio limitations:** the complete list is in
    `docs/studio/STATUS.md`. Each connection uses one token (one tenant), and
    sessions are held in memory.
  - **StrataStudio's UI is tested in Chromium only** (ADR-0075), so far on macOS.
    Firefox, Safari, screen readers and touch were not tried, and field borders miss
    the contrast of WCAG 1.4.11 in the light and dark themes. STATUS.md lists the
    functions without a test. The UI has no import, no tools to create or change
    tables, holds at most 50,000 rows of a result, and shows the time of a whole
    EXPLAIN ANALYZE, not of its steps.
  - **`/api/v1/schema`:** it lists keys from flushed segments only.

## Durability / testing gaps
- Power loss is tested by **simulation** (simfs recorder: lost/torn/reordered
  un-synced sectors, lost un-synced directory operations), sampling 2–6 states
  per crash point rather than enumerating all of them. Devices that ignore
  flush requests ("lying hardware") are out of scope. Damage to the last
  acknowledged WAL record with no later frame is indistinguishable from a torn
  tail (truncated).
- An fsync that fails, followed by a restart and a power loss, is not simulated. On
  Linux the next fsync can succeed without writing the data. The engine does stop at
  the failed one.
- No test notices when certain directory fsyncs are missing: between the two steps of
  an audit log rotation, and before a data key is removed. The code has them.

## Performance
- **Typed columns (ADR-0034):**
  - Only string columns are typed (plain or dictionary). Numeric and value
    columns are still vectors, with no null bitmaps for values.
  - Memtable strings other than `service` and `severity_text` are plain, so
    the dictionary kernels do not apply to them.
  - Selections live within the single scan operator; there is no
    multi-operator pipeline.
- **Commit wake-ups and in-flight I/O (ADR-0032):**
  - Group-commit wake-ups are handed off writer to writer (about 0.3 ms
    mean at 128 writers on HW-REF-7); a single futex word is not
    implemented.
  - The per-device in-flight default (128) is not derived from a measured
    queue depth.
- **WAL v3 (ADR-0031):**
  - A directory with a v3 WAL segment cannot be opened by releases older
    than v3; use `wal_format_version = 2` for a rollback window.
  - Columnar encoding and LZ4 add about 100 ns of ingest CPU per event.
  - Columnar records replay straight into the columnar memtable; row records
    (v1, v2) still pass through row events.
- **Memory accounting (ADR-0030):**
  - Sizes are estimates from metadata and approximate sizes, not exact
    allocator figures; the RSS gap metric measures the difference.
  - Queries can spill only when the server allows it (ADR-0066, above); otherwise
    one that needs more memory than its limits fails.
  - Decoded filters are tracked but cannot be evicted. Only the column,
    partial and result caches give memory back (ADR-0058), so the cache
    region has no hard limit.
  - Elastic caches (ADR-0058):
    - a demand reclaim holds all 64 shard locks of a cache for about
      2 ms per 6 MiB;
    - while caches are shrunk, hit rates drop (a scan ran 15–20% slower
      at the minimum);
    - pressure is polled every second (no PSI `poll()` triggers);
    - on cgroup v1 or macOS there is no pressure signal; only demand
      reclaim works there.
  - Nothing is accounted to the control region.
  - Segment-encoding buffers are not reserved. The memory of index builders is, by an
    estimate up to 3.5 times the real use, so merges are cut or postponed earlier
    than needed. During a flush the background region can briefly exceed its limit.
  - Outside Linux, RSS is read with `ps`.
- **Query log (ADR-0029):**
  - Each tenant sees only its own entries; there is no cluster-admin view.
  - Entries buffered within `query_log_flush_ms` are lost in a crash, and
    entries are dropped (and counted) when the queue is full.
  - The query log is not included in backups.
  - The fingerprint re-tokenizes the query, about 1.75 µs.
  - Row estimates and q-errors are stored for the filter and the aggregation
    only (SYS-12-004).
- **Architecture (ADR-0028):**
  - `stratadb-query` still holds both the executor (L3) and the
    parser/planner (L4).
  - Integers, severity codes and strings are typed columns (strings with a
    validity bitmap); `body` and attribute values are still generic `Value`
    vectors.
  - There are no standalone L1 microbenchmarks.
- Only developer-laptop (HW-REF-7) measurements exist (`benchmarks/reports/`). **No performance claims are made**, and there are no competitor comparisons. No spec Part VIII level is achieved (RELEASE_DECLARATION.md).
- Of the 416 spec Part VIII–IX requirements, most are MISSING
  (PERF_INVENTORY.md; phase plan in ADR-0026).
- The regression gate and the cost ledger work, but on a shared machine
  they give false verdicts: the A/A test found 9 of 27. CI runs only the
  smoke scenario until a dedicated runner exists. The ledger records CPU ns,
  not cycles.
- Per-device I/O latency (ADR-0061):
  - **Cost:** every storage system call pays about 58 ns to be timed,
    about 10% of a fully page-cached 4 KiB read and under 1% of a device
    read.
  - **Degraded device:** it is reported, but nothing is placed elsewhere
    (one data directory).
  - **Not measured end to end:** device degradation by read latency was
    tested with synthetic histograms only.
- Compaction write throttle (ADR-0059):
  - **One rate per engine:** there are no per-device rates.
  - **Not persisted:** a live change (`PUT /admin/compaction/throttle`) is
    lost on restart.
  - **Read and CPU budgets (ADR-0071):** off by default. They hold on average, with a
    burst of one rewrite, do not cover upgrades and index rebuilds, and cannot be
    changed live. `POST /admin/compaction` waits for them on a blocking thread.
  - **Defaults before measurement:** the automatic rate is 64 MiB/s until a
    flush of at least 4 MiB has been measured.
  - **Long merges:** a due flush waits for the rewrite in progress, at unthrottled
    speed. If the ingest memory region fills during it, writers can still be rejected
    after `write_stall_timeout`. Rewrites are not aborted.
  - **A small effect here:** on the development laptop (fast NVMe,
    CPU-bound compaction), pacing lowered commit p50/p99 during compaction
    by only 3–22%, in 3 noisy rounds. Slow or shared devices, where it
    matters, were not measured.
- Effective cgroup limits (ADR-0057):
  - **Read once:** CPU and memory limits are read at startup. After a
    container's limits change, restart the server; only throttling is
    read live.
  - **`io.max`:** reported, but nothing is sized from it.
  - **cgroup v1:** only the memory limit is read; v1 CPU quotas are applied
    only through std's `available_parallelism`, with no throttling metric.
  - **PSI:** averages are read each admission tick; there are no `poll()`
    triggers (SYS-02-030).
  - **Doctor:** `strata doctor host` reads the cgroup of the doctor process,
    not of a running server.
- `strata doctor host` reports but never enforces. The server still starts
  on NFS/overlay data directories (no `allow_unsafe_fs` production mode).
  NIC/IRQ placement, NVMe power-loss protection and C-states are not
  checked, and the checks apply to Linux only.
- The thread inventory is an HTTP endpoint, not a SQL `system.threads`
  table. CPU time is recorded by each thread itself (after tasks and when
  parking), threads are not pinned to cores, and the OS thread
  cross-check is Linux-only.
- Scans run on a shared, fixed pool with cost-based parallelism.
  - The unit of parallel work is a whole segment, not a granule morsel
    (STRATA-SYS-11-007).
  - The per-row cost estimate is a fixed calibration from HW-REF-7, not the
    VIII.12 cost model.
  - Idle workers are used beyond the STRATA-SYS-11-008 base formula
    (ADR-0006).
  - Very short queries (under about 1 ms) pay up to about 45% for the
    handoff to pool threads (report 2026-11-26-scan-pool).
- Segments use LZ4 chunk compression (v2); no zstd cold tier yet. Hot attribute keys (≥ 10 % of
  rows) are shredded into columns (v3); rarer keys stay in per-row maps.
- `WHERE` filters are vectorized and group keys are encoded without copies
  (ADR-0006 updates); shredded keys used only as `GROUP BY` keys are not
  decoded at all, but other group keys from per-row maps still are.
  Projection and sort keys are still materialized per matched row (top-k
  `ORDER BY … LIMIT` bounds how many are kept). Queries naming specific attribute keys decode only those keys;
  queries using whole maps (`attributes`, `SELECT *`) decode the maps of the rows left after the filter (ADR-0063). Segment scans of sorted and
  aggregate queries are parallel (ADR-0006); unsorted `LIMIT` scans, the
  memtable and the final merge are sequential; float `sum`/`avg` may differ in
  the last bits from a sequential scan. Whole-map predicates (`attributes = …`) use the scalar path. Memtable
  snapshots copy chunk pointers (O(chunks), ADR-0033). Memtable chunks prune by time and
  severity only (no Bloom or key filters).
- Late materialization (ADR-0063):
  - A chunk is read whole, also for a few rows; there are no granules.
  - A query does not report damage in a column it turned out not to need.
  - An attribute key in the filter is read again with the whole map. With the
    column cache on, that key is read from disk even when the map is cached.
  - With the column cache on, a miss decodes the whole column.
  - `LIKE`, `ILIKE` and `=` on `body` cost somewhat more than before when a
    segment's bodies are not all strings.
  - Near its memory limit a query can be refused where it was accepted before, or
    the other way round.
- Memtable parts (ADR-0033):
  - Columns a query shares with the memtable count in the ingest region, not
    against the query's limit.
  - Batches below 256 rows are kept as rows, so queries copy the columns they
    need from them. Unused row slots of a block (at most 63 per open block) are
    not charged to the ingest region.
  - There is no benchmark report for them yet, and no automatic guard against a
    query over many small batches getting slower.
- Planning runs on the network threads, before the query is queued.
- `LIKE` of a column against a long pattern that mixes `%` and `_` costs up to text
  length times pattern length per row.
- Partial group tables of parallel workers are merged by one thread, and two or more
  group keys that are not all codes are copied into a buffer per row.
- Start-up (ADR-0072): it still grows with the number of segments, since every file is
  opened and its footer kept in memory. A cold disk and Linux were not measured. The
  helper threads of an open are not in the thread list. An encrypted database starts
  a new WAL file at each open, with its fsyncs.
- Group commit is adaptive (one fsync in flight per WAL). Waking the
  writers of a group uses a condition variable's `notify_all`, not O(1)
  syscalls (STRATA-SYS-07-006). The fsync latency and arrival-rate
  estimates are per process and start cold after a restart.
- Storage file data (segments, WAL, manifest, backups) is read and written
  through the I/O engine (ADR-0027). Only the portable `pread`/`pwrite`
  backend exists, no io_uring. Namespace operations (rename, directory fsync,
  unlink) go through `fsutil`. Every open WAL file keeps a descriptor.
- `strata doctor` has no cluster connectivity or peer clock-skew checks
  (single node); its memory check is an upper bound on engine budgets, not a
  measurement; `--deep` costs a full scan.
- Manifest is rewritten in full on every flush, compaction, retention rewrite,
  obsolete-file cleanup and retention-policy change.

## Semantics
- **JSON floats with 16 or 17 significant digits** can be stored one unit in the
  last place off (about one in ten such numbers in a test), so an equality
  filter with the value that was sent finds nothing. The likely cause is
  `serde_json` without its `float_roundtrip` feature. Turning it on changes the
  stored value of retried batches, and with it their idempotency check.
- **`strata indexes verify`** can call filters of freshly written segments stale
  and recommend a rebuild. The filters are sound and answers are right; the
  cause is not known.
- Without `ORDER BY`, unpaginated result order is unspecified (paginated
  queries use commit order).
- Pagination (ADR-0023) is keyset-based: each page rescans candidate segments
  (pruned by commit sequence, and by time when ordered by `event_time`), so deep
  pages of other orders cost about as much as the first. Aggregates and EXPLAIN
  cannot be paginated. Rows removed by retention between pages are skipped.
- Query memory budget is an estimate, not exact accounting.
- StrataQL (ADR-0074): `SELECT DISTINCT … LIMIT` reads all matching rows; `HAVING` does
  not lower the memory a query needs; errors found after parsing name the part but
  not its place; no `ORDER BY` over aggregates that are not selected.
- Fixed limits without a server setting: 100 million rows scanned per query, and
  at most 8 scan workers per query, also on larger machines.
- `strata query` and `strata shell` read `logs`, `system.parts`, `system.build_info`
  and `system.columns`; the other system tables need the server.
- `EXPLAIN ANALYZE` bypasses the partial and result caches, so it cannot show
  their effect.
- `strata` CLI requires exclusive access to the data directory (no server
  must be running) and trusts the operator-supplied `--tenant`; this includes
  `export`, `ingest` and `shell`. There is no HTTP export endpoint yet.
- Export formats are NDJSON, CSV and Parquet (ADR-0025: CLI only, events only,
  uncompressed, no resume). Parquet import reads uncompressed/snappy/gzip/lz4,
  not zstd or brotli. CSV cannot distinguish
  missing from null and is not formula-escaped. An attribute that holds an object
  with serde_json's marker key `$serde_json::private::RawValue` may not survive a
  Parquet round trip (found by reading, not reproduced).
- Resumable imports rely on the idempotency window: 7 days / 5 000 000 keys in
  `strata`, but a server that merges in between keeps only its own window.
