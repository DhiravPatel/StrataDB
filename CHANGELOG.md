# Changelog

## Unreleased (0.0.1)
### 2026-12-27: more of StrataQL, limits per client, bounded background work
**Read before upgrading** (behaviour that changes)
- **`GROUP BY 1` groups by the first select item,** no longer by the constant 1, so
  `SELECT count(*) FROM logs GROUP BY 1` is now an error. `GROUP BY (1)` keeps the
  old meaning. `DISTINCT`, `HAVING` and `BETWEEN` are reserved words: as aliases
  they need quotes in `GROUP BY` and `HAVING`. The texts of syntax errors changed,
  `syntax error at offset N` did not (ADR-0074).
- **One client address gets at most a quarter of `max_connections`** (2500 by
  default); further connections are closed without an answer. Raise `[limits]
  max_connections_per_client` for a fleet behind one NAT address, and list reverse
  proxies in `[security] trusted_proxies`. Loopback is exempt (ADR-0068).
- **Failed logins get `429` from the 11th in a second** of one client on. Before,
  it was the 51st of all clients together.
- **Audit records of failed logins and denials contain the client's address,** which
  is personal data in some jurisdictions.
- **The audit log rotates** at 64 MiB. All files are kept unless you set a limit. Do
  not use logrotate on it. After a rotation an older version reports the chain as
  broken. `audit-verify` exits with 3, no longer 1, for an altered log (ADR-0069).
- **Ingest answers:** a request that needs more memory than the ingest region gets
  `413`, no longer a `429` that is not retryable. A slow OTLP body gets `503`, no
  longer `408`. With a small region, large requests that used to pass can wait or be
  refused (ADR-0073, docs/api/ingestion.md).
- **A backup directory inside the data directory is refused,** over HTTP too. Move it
  first; `strata doctor --config` warns about one (ADR-0070).
- **`LIKE` between two constants** is refused when the product of their lengths is
  over 1,048,576 bytes. `LIKE` on columns is not affected.
- **Rust API:** `Engine::enforce_retention` returns `Ok` with `failed` and
  `first_error` where it returned `Err`.

**Added**
- **StrataQL (ADR-0074):** `GROUP BY` by alias or position, `HAVING`, `SELECT
  DISTINCT`, `[NOT] BETWEEN`, and error messages with line, column, what was expected
  and a suggestion.
- **`count(DISTINCT x)`,** exact, within the memory limit of the query (ADR-0064), and
  **`approx_top_k(x, k)`,** the most frequent values with count and error, exact up to
  1024 different values per group, or 4k if that is more (ADR-0065).
- **Queries over their memory limit can continue on disk** (`GROUP BY` and `ORDER BY`;
  ADR-0066). **Off by default,** because its speed has not been measured: set `[limits]
  spill_max_bytes_per_query`. Results are those of the query in memory.
- **System tables (ADR-0067):** `system.build_info`, `system.parts`, `system.columns`,
  and with `cluster.read` also `system.snapshots`, `system.workload_stats` and
  `system.metrics`. The first three also work in `strata query` and `strata shell`.
- **Time limits as settings** (`[limits] head_timeout_ms`, `keep_alive_timeout_ms`,
  `body_timeout_ms`, `write_stall_timeout_ms`) and metrics `strata_net_*`,
  `strata_auth_failures_total`, `strata_tls_reloads_total` (ADR-0068).
- **A new TLS certificate is loaded without a restart,** within 10 s or on SIGHUP. A
  broken one leaves the old one in use. With TLS, SIGHUP no longer ends the server.
- **`strata keys rewrite`** moves every file to the newest data key and can remove
  older keys that nothing needs. `keys status` shows files and bytes per key.
  `strata backup verify --without-key` (ADR-0070).
- **`strata-server audit-show`** and the `[audit]` settings (ADR-0069).
- **`[storage]`** `idempotency_window_s`, `idempotency_max_keys`,
  `merge_max_read_bytes_per_sec` and `merge_max_cpu_percent` (the last two are off by
  default), with metrics for postponed, split and paused background work.
- **`rows_materialized`,** the counts of the new aggregates and those of spilling in
  the query stats and in `system.query_log`.
- **StrataStudio:** tests of the interface in a headless browser, and a systemd unit,
  an image and a compose service, which have not been run yet (ADR-0075).
- `strata-bench startup` measures how long a database takes to open.

**Changed**
- **Queries need fewer CPU instructions,** with the same results: filters, group keys
  and aggregates run over chunks of rows. Instructions per row on 100,000 generated
  rows in segments, `f817f26` against the merged query changes: count over a time
  range −71.1%, `GROUP BY severity` −57.9%, average of an attribute −54.5%. Clock times
  were not judged (updates in ADRs 0037, 0038, 0052 and 0063).
- **A start after a clean shutdown** skips the fsyncs that only a killed process makes
  necessary. Segments and WAL records are opened by several threads, and a shutdown
  can retire a large flushed WAL file (ADR-0072).
- **Retention and compaction work in bounded steps** and pause for flushes. `POST
  /admin/compaction` reports `paused`. `strata retention enforce` exits with an error
  when a segment could not be rewritten. The memory of index builders counts in the
  background region (ADR-0071).
- **Token and permission are checked before the body is read,** and the token again
  afterwards. A refusal of an unread body comes with `Connection: close`.
- `Retry-After` of the event rate quota is the real wait.
- `strata` remembers `--import-id` batches for 7 days and up to 5,000,000 keys.
- **Plan cache:** queries that differ only in white space, comments or the case of
  keywords share a plan. A repeated `ORDER BY` key is ignored; a cursor issued before
  the upgrade for such a query is refused once (ADR-0040).
- `GET /api/v1/schema` lists all tables, with `description` and `requires`.
- **Parquet import** maps JSON columns without `serde_json::Value`: 64,600 to 30,700
  instructions per row, 57,400 with `--import-id`.
- CI: actions v7, a job for the studio's interface, and tests of group commit and of
  the load generator that do not depend on the speed of the machine.

**Fixed**
- **Power loss after a killed process** could take a whole data directory, backup or
  restored database, because nobody had made its name durable. Opening, backup and
  restore do that first now; so do the audit log and the token file.
- **Retention could be stuck for good:** a backlog larger than the background memory
  region, or one damaged segment, stopped it for that tenant and all after it. Expired
  segments are now dropped without being read. A merge group larger than the region
  was postponed forever; it is made smaller.
- **A busy tenant could push out the idempotency keys of others,** whose retries were
  then stored twice. Every tenant keeps a fair share.
- **A crash in the middle of an audit record** blocked the start and all admin actions
  until somebody repaired the file. The torn end is moved aside and recorded.
- **`keys rotate-dek` and `keys status`** cover the query log, and an interrupted
  rotation is finished by running it again. Until then the server does not start.
- **Backups:** a destination that is a link, ends in `/.` or lies in what is copied is
  refused before copying. A failed run removes its `<name>.tmp`, and one that is not
  an unfinished backup is no longer deleted.
- **A hit in the result cache** says which values are estimates; it said 0, which means
  exact.
- **Estimates and q-errors** of queries answered from metadata or caches, and of
  `EXPLAIN`.
- **Slow but steady readers** of a response could be taken for stalled ones. Seen in a
  test with a short limit, not with the default one.
- A page cursor made by hand could overflow the count of returned rows (a panic only in
  builds with overflow checks; found by libFuzzer in CI).
- A data directory is unlocked as soon as its engine closes, even while the process
  starts another program.
- **StrataStudio:** the Errors line of the dashboard counts invalid queries and
  timeouts, and cancelled queries have their own. Menus act on the server selected in
  the tree. Enter saves dialogs. Rows stay visible at a zoom of 200 %.

**Security**
- **Small ingest requests could take far more memory than the server was given.** Body
  and events are reserved in the ingest region before they are allocated (ADR-0073).
- **One address could hold every connection or TLS handshake,** and one client's failed
  logins changed what others were answered (ADR-0068).
- **Planning took quadratic time** for queries with thousands of conditions, outputs or
  sort keys, before admission and without a time limit.
- **`audit-verify` accepted** repeated keys, extra fields and spaces that the hash does
  not cover. A line must now be byte for byte what was written.
- Errors of `POST /admin/backup` no longer show paths of the server.

### 2026-12-26: correctness, security and execution
**Fixed**
- **Acknowledged writes could be lost on a crash of an encrypted database.** When
  the last WAL file was empty at open (every restart with encryption, or after a
  WAL version change), the first flush deleted the WAL file in use. Upgrade
  encrypted deployments. The old server can lose these writes at its last clean
  stop too: follow step 2 of docs/runbooks/upgrade.md before stopping it.
- **Recovery is durable before it is relied on.** Opening a database fsyncs the
  data directory, `segments/`, `wal/` and the last WAL file first, so a power loss
  right after a restart cannot undo what recovery reported.
- **One JSON document could stop the server.** JSON inside strings is no longer
  parsed (RUSTSEC-2026-0650), and `serde_json` is updated to 1.0.157.
- **OTLP requests could exhaust memory.** Resource and scope fields are copied into
  every record; a request whose copies exceed 1 GiB now gets `400`.
- **Long or deeply nested queries could end the server** by overflowing a stack.
  `AND`/`OR` chains are evaluated without recursion, and nesting is limited.
- **Failed logins** no longer grow the audit log without limit or block the network
  threads (ADR-0022).
- **Plaintext after an encryption upgrade.** `strata upgrade --key-file` also
  deletes the old WAL files and covers the query log. `--dry-run`, checks and read
  commands with a key no longer turn encryption on. `keys rotate-kek` also covers
  the query log.
- **CLI on encrypted directories:** `segments list`, `retention inspect` and
  `upgrade --backup-to` use the key; `doctor --config` uses the configured one.
- **Backups:** a killed backup is no longer listed as one, a second backup waits for
  the first instead of deleting its files, and a bare name such as `--output bk` works.
- **Flushes no longer wait for paced compaction** (ADR-0059): writers stalled on
  memory are released when the merge in progress ends, at full speed.
- **SIGTERM flushes the memtable** and closes the engine. Before, the close could be
  skipped (the WAL kept the data).
- **StrataStudio could send a saved token to another server.** Changing the address
  of a connection, or weakening its certificate check, kept the token; it now has
  to be entered again. Without a studio password, any process on the machine could
  make such a change.
- Internal errors are logged once instead of twice, and the query log's directories
  are readable by the owner only.

**Added**
- `strata wal truncate-damaged`: shows, and with `--accept-data-loss` cuts off, a
  damaged tail of the last WAL file (docs/runbooks/recovery.md).
- HTTP connection limits: `[limits] max_connections` and `shutdown_timeout_ms`;
  timeouts for heads (75 s), bodies (120 s) and stalled readers (30 s).
- `strata-server healthcheck` asks for readiness instead of liveness and has
  `--tls`; the container image uses it.
- `strata doctor` warns about unfinished backups and files left in plaintext, and
  `--deep` checks column statistics for false negatives.
- `sdk/python` has a `pyproject.toml` for local installs (not published).

**Changed**
- **Queries read their sources in stages (ADR-0063):** filter columns first, the
  rest only for the rows left; strings are compared in place. Results are the same.
  EXPLAIN shows `read in stages`. A query no longer reports damage in a column it
  did not need to read.
- **Less work per row** in JSON and OTLP mapping, in building segment indexes, in
  segment verification, and in flushes, which borrow their rows. The stored bytes
  are the same.
- **Memtable parts (ADR-0033):** batches of 256 rows or more keep their columns, and
  queries share them. Batches below 64 rows, single events included, share blocks
  of rows. Results are the same.
- **StrataStudio has a new UI (ADR-0062)** that follows pgAdmin 4 in layout, names,
  colours and shortcuts, and replaces the UI of ADR-0060. What StrataDB cannot do
  stays in its place, disabled, and says why.
  - **New:** workspaces and tabs that can be moved, split and maximised; an Explain
    diagram and a Graph Visualiser; scripts, completion, find and replace,
    formatting and macros in the Query Tool; Export Data, Search Objects,
    preferences with a shortcut editor, and a high contrast theme.
  - **Numbers keep all their digits,** also beyond 2^53. Before, the browser
    rounded them.
  - Query tabs come back after a reload, and an expired session asks for the
    password without losing work.
  - Two fonts, Roboto and Source Code Pro, are embedded under their own licences.
- **429 answers** for a limit that a retry cannot get past (result rows, rows
  scanned, `page_size`, memory the query alone exceeds, a batch larger than the
  ingest region) say `"retryable": false` and carry no `Retry-After`.
- A disconnect also cancels a query that is not streamed; it is logged as
  `cancelled`.
- A 401 or 403 is sent before its audit record is durable.
- `async` durability uses one more thread (`sx-maint-wal`), so the thread budget is
  `net + scan + blocking + 7`. A configuration at exactly the old limit is refused.
- JSON parsing counts in the `validate` stage of `strata_insert_stage_seconds`, no
  longer in `decode`.
- `GET /api/v1/version` reports the formats really written, and 413 answers are JSON.
- `parquet` 54 to 59.3.3 (CLI only; RUSTSEC-2026-0435 in `thrift`).

### Added
- **StrataStudio (ADR-0041).** A pgAdmin-style web UI, `strata-studio
  serve`. It provides:
  - a connection registry with masked tokens;
  - a query tool with paging, cancel, EXPLAIN and export;
  - a live dashboard;
  - a query log browser;
  - admin actions with confirmations.

  It proxies to StrataDB servers, so tokens never reach the browser. See
  `docs/studio/README.md`.
- **New server endpoints for clients and StrataStudio (ADR-0042):**
  `GET /api/v1/whoami`, `GET /api/v1/schema` (attribute keys from
  metadata), `GET /api/v1/queries` (the caller's queued and running
  queries) and `GET /api/v1/admin/backup` (backup list). A `page_size` on
  aggregate or EXPLAIN queries is now ignored (`"paginated": false`)
  instead of rejected.
- **Column statistics (ADR-0048).** New segments record per-column
  min/max and presence (footer extension 4, optional for older readers).
  - **Pruning:** comparisons and `IN` lists on any column (service,
    attributes, ingest time, body, ids) skip segments that cannot match.
  - **Ordered `LIMIT`:** `ORDER BY column ... LIMIT k` skips segments that
    cannot reach the top k.
  - **Older segments:** `strata indexes rebuild` adds statistics to them.
- **Cardinality estimates (ADR-0049).** New segments record value
  distributions per column (footer extension 5, optional for older
  readers): HyperLogLog distinct counts, the 64 most common values and
  equi-depth histograms.
  - **Estimates:** rows passing `WHERE` and aggregation groups, with
    dampened `AND` for correlated predicates. They are shown in EXPLAIN
    and EXPLAIN ANALYZE (with q-errors), in query stats, and in
    `system.query_log`.
  - **Metrics:** `strata_query_operator_q_error{operator}`.
  - **Filter order:** the estimates seed the vectorized filter's
    conjunct order.
  - **Configuration:** `[storage] column_sketches` (default on) and
    `[storage] column_stats` are now configurable.
  - **Older segments:** `strata indexes rebuild` adds distributions to them.
- **`approx_count_distinct(x)` (ADR-0050).** A new aggregate, usable with
  `GROUP BY`, `ORDER BY` and `LIMIT`.
  - **Accuracy:** exact up to 256 distinct values, then a HyperLogLog
    estimate with ≈ 1.6% standard error.
  - **Memory:** at most 4 KiB per group, charged to the query's memory
    limit.
  - **Determinism:** results are identical whatever the parallelism,
    caches or compaction.
  - **Reporting:** `stats.distinct_estimated` reports how many results are
    estimates, and EXPLAIN names the algorithm and its error.
  - **Cost:** about +6% to +13% over `count(x)` on the same column, and
    3000× less memory than an exact `GROUP BY x`.
- **Faster `count(x)` and `approx_count_distinct(x)` (ADR-0051).** Column
  arguments are read in place instead of being copied per row, and
  dictionary entries are hashed once per batch: 1.6–3.7× faster, with
  identical results. `stats.args_in_place` shows when it applies;
  `QueryOptions::enable_arg_refs` turns it off.
- **Faster `sum`, `avg`, `min` and `max` (ADR-0052).** Column arguments
  are borrowed in place, and `min`/`max` copy a value only when it
  becomes the new minimum or maximum: 1.7–3.9× faster, with identical
  results and errors.
- **Cheaper per-row evaluation (ADR-0053).**
  - **What changed:** attribute columns are looked up without building a
    key per row. Comparisons, `IN`, `IS NULL`/`MISSING` and `LIKE` work on
    borrowed values.
  - **Speed:** 1.2–3.3× faster predicate evaluation per row. Whole
    queries are 10–38% faster where they evaluate computed group keys or
    aggregate arguments, with smaller gains for row outputs and top-k
    sort keys. Results are identical.
- **Per-device I/O latency (ADR-0061).** New metric
  `strata_io_latency_seconds{device,op}`: a latency histogram per device
  for reads, writes and fsyncs, with devices named like `nvme0n1p2`.
  - **Read health:** the device is reported `DEGRADED` when reads stay
    above 10× their usual p99 (at least 10 ms) for 30 s.
  - **`/ready`:** a `device` object with the state and the reason.
- **StrataStudio, redesigned as a desktop-style admin workbench
  (ADR-0060).** Its UI was replaced on 2026-12-26, see above. It followed the
  layout and palette of pgAdmin-style tools; the code, icons and branding are its own.
  - **Menu bar:** File, Object, Tools, Help.
  - **Object Explorer:** a tree of servers, databases, tables, columns
    and live attribute keys, with right-click menus (View/Edit Data,
    Count Rows, Query Tool, …).
  - **Browser tabs:** Dashboard, Properties, SQL, Statistics and
    Dependencies, following the selected object.
  - **Query Tool:** F5/F7/Shift+F7/F8, an editor with line numbers, Data
    Output with typed columns, Messages, Explain and a status bar.
  - **Dashboard:** live graphs and a cancellable Sessions list.
  - **Light and dark themes.**
- **Compaction writes are paced (ADR-0059).** Compaction, retention
  rewrites, upgrades and index rebuilds write their output through a token
  bucket.
  - **Rate:** `[storage] merge_max_write_bytes_per_sec`, by default half of
    the device write bandwidth measured from flushes. It is four times
    that while no query runs and nothing is ingested, and it can be set
    live with `PUT /api/v1/admin/compaction/throttle`.
  - **Foreground first:** flushes are never paced. A paced rewrite
    finishes at full speed as soon as a flush, backup or retention call
    waits for it, or the server shuts down.
  - **Metrics:** `stratadb_merge_*` and `stratadb_device_write_bandwidth_bytes`.
- **Fixed: metrics could wait for compaction.** `/metrics` (engine
  statistics) no longer waits while a compaction holds the manifest lock.
- **Caches give memory back (ADR-0058).** The decoded-column, partial
  aggregate and result caches now shrink before anything fails for
  memory:
  - **On demand:** a query, memtable or merge that does not fit the
    process budget makes the caches shrink by the shortfall, down to
    `[memory] cache_min_ratio` of the cache region (default 0.25). The
    query pool may use what they give back.
  - **Under pressure:** when the cgroup's working set
    (`memory.current − inactive_file`) reaches
    `memory_pressure_watermark` (default 0.90) of `memory.high` /
    `memory.max`, or memory PSI is high, the caches drop to the minimum
    until it passes.
  - **Reporting:** `strata_cache_pool_*`, `strata_memory_pressure`, and
    `cache_pool` / `pressure` in `GET /api/v1/admin/memory`.
- **Sized from the container's limits (ADR-0057).** The server reads its
  cgroup v2 `cpu.max`, cpuset, `memory.max`, `memory.high` and `io.max`,
  including the limits of parent cgroups.
  - **CPUs:** scan and network threads, the thread budget and the default
    query parallelism use `floor(quota)` limited by the cpuset. A
    `--cpus=3.5` container gets 3 workers on any host.
  - **Memory:** the budget is 0.80 of the smaller of `memory.max` and
    `memory.high`.
  - **Throttling:** `strata_cgroup_cpu_throttled_seconds_total` and
    related series. Admission control treats a throttled interval as
    CPU-saturated.
  - **Reporting:** the `effective resource limits` startup line, a `cpu`
    object in `GET /api/v1/admin/threads`, and `strata doctor host`.
- **Percentiles: `approx_quantile(x, q)` (ADR-0056).** For example
  `approx_quantile(attributes['latency_ms'], 0.99)` for p99 latency.
  - **Accuracy:** exact up to 256 values per group, then within 1% of the
    exact value (a DDSketch of at most 32 KiB per group).
  - **Determinism:** results are identical whatever the parallelism or
    cache.
  - **Flagging:** estimates are counted in `stats.quantile_estimated` and
    stated in EXPLAIN.
- **Group tables sized from the estimate (ADR-0055).** Aggregations with
  many groups reserve their hash tables before the scan, from the
  estimated group count, instead of growing by doubling. Peak memory is
  unchanged. The table build is about 1.8× faster, though whole queries
  gain little (within measurement noise). `stats.groups_presized` and
  EXPLAIN ANALYZE show it; `enable_group_presize` turns it off.
- **Faster `ORDER BY … LIMIT` (ADR-0054).** Rows that cannot make the
  top k are rejected by reading their sort keys in place, without
  copying them: 1.6–2.1× faster top-k queries, with identical results.
- **Fixed: aggregates over many segments ran out of query memory.** Each
  per-segment partial waiting for the merge kept a 1 MiB reservation
  batch, so an aggregate over about 256 small segments hit the default
  256 MiB query limit. Partials now keep only what they use.
- **Fixed: plaintext left after an encryption upgrade.** Once encryption is
  enabled, replaced plaintext segments are deleted as soon as no reader
  holds them, instead of being kept for `old_segments_lifetime` (8 min).
- **Streamed query results (ADR-0047).** With `"stream": true`, a query
  whose result exceeds 4096 rows starts its 200 response while it runs.
  - **Bounded:** at most 16 blocks are queued per query. A slow client
    pauses the query, and a disconnect cancels it.
  - **Status codes:** smaller results and early errors are unchanged.
  - **Late errors:** an error after rows were sent ends the body with
    `"partial": true` and `"error"`.
- **Query result cache (ADR-0046).** Configure `[limits]
  result_cache_bytes`, then send `"use_query_cache": true` (and optionally
  `"query_cache_ttl_ms"`) on a query.
  - **Effect:** an identical query over unchanged data is answered from
    the cache.
  - **Invalidation:** any write, flush or compaction affecting the tenant
    invalidates it.
  - **Observability:** `result_from_cache` in the stats, `/admin/caches`,
    and the `strata_result_cache_*` metrics.
- **Partial aggregate cache (ADR-0045).** An opt-in
  `[limits] partial_cache_bytes` caches each segment's aggregate partial.
  - **Effect:** a repeated or refreshing dashboard query rescans only new
    segments, the memtable, and the segments on the edge of its time
    window.
  - **Correctness:** results are identical whether a partial is cached or
    not.
  - **Observability:** `partials_from_cache` in the query stats,
    `/admin/caches`, and the `strata_partial_cache_*` metrics.
- **Faster query responses (ADR-0044).**
  - **Encoding:** result rows are encoded to JSON column by column (587
    MB/s per core, 3.2× the previous path) with byte-identical output.
  - **Off the async threads:** encoding now happens on the blocking pool,
    not on the async threads.
  - **No extra copy:** the encoded rows are not copied again into the
    response body.
- **Faster ORDER BY (ADR-0043).**
  - **`LIMIT` queries:** `ORDER BY ... LIMIT k` skips rows that cannot
    reach the top k before building them, with one bound shared by all
    scan workers. Measured 2.2–2.6× faster.
  - **Full sorts:** they use normalized keys with radix sort (kernel
    1.8–9×), each segment's rows are sorted in parallel, and the runs are
    merged by a loser tree.
  - **New stats:** `sort_runs_merged` and `topk_rows_skipped`.
- **Changed: exact numeric ordering.** ORDER BY now compares integers and
  floats exactly, so the order is total even beyond 2^53, where it was
  ill-defined before.
- **Decoded column cache (ADR-0042).** An opt-in
  `[storage] column_cache_bytes` caches decoded segment columns,
  scan-resistant (SLRU) and charged to the cache memory region. Metrics:
  `strata_column_cache_*`, and `column_cache_hits` in query stats.
- **Faster latest-rows queries, plan cache, connection options (ADR-0040).**
  - **Latest rows:** `ORDER BY event_time [DESC] LIMIT k` reads the newest
    (or oldest) segments first and stops as soon as the k-th row beats
    every remaining segment, with the same results.
  - **Plan cache:** repeated queries skip parsing and planning. It is
    bounded and sharded, with stats at `/api/v1/admin/caches` and
    `strata_plan_cache_*`.
  - **Connections:** client connections use `TCP_NODELAY` and TCP
    keepalive.
  - **Estimates:** query stats and `system.query_log` record estimated vs
    actual rows (`est_rows`, `q_error`), with the histogram
    `strata_query_estimate_q_error`.
- **Snapshot catalog (ADR-0039).**
  - **Cost:** queries take their snapshot from a lock-free published view,
    in constant time whatever the number of segments (about 0.25 µs,
    against 5.8 µs at 1,500 segments).
  - **Visibility:** `GET /api/v1/admin/snapshots` lists open snapshots
    with the query holding each and the replaced-segment bytes it keeps on
    disk. New metrics: `strata_snapshots_open`,
    `strata_snapshot_oldest_age_seconds` and `strata_obsolete_retained_*`.
    A warning is logged above 10% of the disk.
  - **Deletion delay:** replaced segments are deleted only after
    `[storage] old_segments_lifetime_s` (default 480 s) without readers.
- **Faster string filters (ADR-0038).**
  - **ILIKE:** literal patterns on ASCII text use ASCII case folding,
    about 20× faster per row, with Unicode folding unchanged for other
    text.
  - **LIKE:** `'%x%'` uses a prebuilt SIMD finder.
  - **AND:** conditions are evaluated in an adaptive order, cheapest and
    most selective first.
  - **Planner:** constant comparisons and duplicate conditions in `WHERE`
    are folded at plan time.
  - **Columns:** string columns without missing values hold no validity
    bitmap.
  - **EXPLAIN ANALYZE:** it reports conjunction reorders.
- **Aggregates from metadata and on dictionary codes (ADR-0037).**
  - **Metadata answers:** `SELECT count(*), min(event_time),
    max(event_time)` skips reading any segment or memtable window that the
    filter fully covers. That includes unfiltered queries, time ranges
    containing the whole segment, and severity filters, using each
    segment's exact severity counts. A total count fell from 3.4 ms of CPU
    to 0.003 ms.
  - **Code aggregation:** `GROUP BY` on dictionary or severity columns
    aggregates on codes (3.4–3.8× faster for `GROUP BY severity`).
  - **Memory:** aggregation reserves hash-table growth against the query
    memory limit before allocating.
  - **EXPLAIN ANALYZE:** it shows the hash table (variant, groups,
    capacity, resizes, bytes).
  - **API:** responses report `stats.sources_from_metadata`.
- **Workload classes and admission (ADR-0036, spec VIII.11).**
  - **Classes:** queries are `interactive`, `normal` or `batch`, chosen
    from a plan-time cost estimate. Operators can set a class per tenant,
    and a request's `workload_class` can only lower it.
  - **Queueing:** a query without a free slot waits in a bounded fair
    queue by class, then tenant, then arrival. Its position is visible
    through `GET /api/v1/query/{id}`, and it can be cancelled while it
    waits.
  - **Refusals:** a full queue or a timed-out wait gets 429
    `TOO_MANY_QUERIES`; memory pressure gets 503 `SERVER_OVERLOADED`. Both
    carry `retry_after_ms`.
  - **Long queries:** a query running past twice its class budget is
    demoted one class.
  - **Batch slots:** an AIMD controller shrinks them when interactive p95
    is over target under CPU saturation.
  - **Scan pool:** it schedules morsels by class weight (8:4:1) and tenant,
    and lower-class queries lend their thread to, or yield to,
    higher-class work.
  - **Observability:** new `[workload]` config section,
    `/api/v1/admin/workload`, `strata_workload_*` and
    `strata_scan_pool_class_cpu_seconds_total`.
- **System state machines (ADR-0035, spec IX.22).**
  - **Machines:** query, insert, WAL segment, merge task, table, server and
    device lifecycles are tracked against the spec's transition tables.
  - **Metrics:** `strata_state_seconds{machine,state}`,
    `strata_state_entities` and `strata_state_illegal_transitions_total`
    in `/metrics`.
  - **Readiness:** `/api/v1/ready` reports the server state and returns 503
    while starting or draining.
  - **Device health:** a device health monitor marks the server `DEGRADED`
    when WAL fsync p99 stays above 4× its baseline for 30 s. Disk below the
    reserve makes the table `READ_ONLY`.

### Changed
- `stats.elapsed_ms` of query responses is measured from the request's arrival, so `queue_us + parse_us + plan_us + exec_us <= elapsed_ms` holds again (parse, plan and admission run before the worker; the old start point excluded them).
- **Typed string columns and selection vectors (ADR-0034).**
  - **String columns:** they are now `StrColumn`, either plain (one text
    buffer) or dictionary-encoded as decoded from segments. There is no
    per-row allocation.
  - **Dictionary kernels:** filters on dictionary columns evaluate once per
    distinct value. `GROUP BY` on dictionary columns and on `severity` uses
    pre-encoded keys.
  - **Selections:** the executor walks per-chunk selections, and a global
    `count(*)` counts selection sizes.
  - **Effect:** 1.18× on the standard query suite and 2.9× on GROUP BY
    severity; no query is slower.
  - **API:** `ColumnData::Strs` now holds a `StrColumn`.
- **Columnar memtable (ADR-0033).**
  - **Storage:** unflushed rows are stored as per-tenant column chunks with
    a published row count, instead of a vector of `Arc<Event>`.
  - **Snapshots:** they copy chunk pointers (O(chunks)), where they used to
    clone every row.
  - **Pruning:** queries prune memtable chunks by their time and severity
    zone maps (`memory_chunks_pruned` in query stats and `EXPLAIN`).
  - **Freeze and replay:** freezing is O(1), and WAL replay decodes
    columnar records straight into columns.
  - **Effect:** 3.1–3.2× faster time- and severity-filtered queries over
    unflushed data, at about +4–9% ingest CPU.
  - **API:** `Snapshot::memory_rows()` is replaced by `memory_row_count()`
    and `memory_views()`.
### Fixed
- **Concurrent fsync during rotation.** A WAL segment rotation could fsync
  the old segment while a group-commit leader's fsync was still running.
  Rotation now waits, so one fsync is ever in flight per WAL (spec
  STRATA-SYS-07-005, ADR-0032).
### Added
- **Per-device in-flight I/O bound.** Set with `[storage]
  io_max_inflight_per_device` (default 128), with `strata_io_inflight*`
  metrics.
- **Commit wake-up histogram.** `strata_wal_commit_wake_seconds`.
- **Wake-up alternatives measured.** Broadcast and sharded designs were
  measured slower than the existing hand-off, which stays (ADR-0032).
- **WAL v3: columnar batch payloads (ADR-0031, spec STRATA-SYS-07-002).**
  - **Format:** WAL records now carry columnar batches: the tenant is stored
    once, timestamps as deltas, `service` and `severity_text` as
    dictionaries, and the body is LZ4-compressed from 16 KiB. This is new
    record types 3–4 in WAL format v3.
  - **Effect:** WAL bytes per event fall about 3.3× (232 → 70 B on the
    app-logs profile), at about 19% more ingest CPU.
  - **Compatibility:** v1–v2 WALs replay unchanged.
  - **Rollback:** `[storage] wal_format_version = 2` keeps writing the row
    format for a rollback window (see runbooks/upgrade.md).
  - **Metrics:** `strata_wal_bytes_total` and `strata_wal_records_total`.
  - **Upgrade note:** releases older than this cannot open a data directory
    once it holds a v3 WAL segment.
- **Memory accounting hierarchy (ADR-0030).**
  - **Budget and regions:** a process budget (0.80 of the cgroup or
    physical memory limit, `[memory]` settings) is split into control,
    ingest, cache, background and query regions, with a node for each tenant
    and each query.
  - **Queries:** they reserve operator state, and column batches before
    reading them. A refused query fails with `MEMORY_LIMIT_EXCEEDED`, naming
    the tracker path and the top 5 consumers, with other tenants shown as
    `<other>`. Queries can wait for memory (`memory_wait_timeout_ms`).
  - **Ingest:** writes reserve memtable memory before the WAL append, stall
    for a flush when the region is full, then fail retryably.
  - **Compaction:** it is postponed when background memory is full.
  - **Monitoring:** RSS is compared with tracked memory every 10 s
    (`strata_memory_untracked_bytes`). New: `GET /api/v1/admin/memory`, the
    `strata_memory_*` metrics, a `query_memory_bytes` tenant quota, and
    `memory_reserved_peak` in `system.query_log`.
  - **Behaviour change:** a query's memory limit now also covers the column
    batch being scanned.
- **`system.query_log` (ADR-0029).**
  - **Recording:** every query, failed and rejected ones included, is
    recorded under its tenant. Each entry holds a normalized 64-bit
    fingerprint, `queue_us`, `parse_us`, `plan_us`, `exec_us`, `cpu_us`
    (counting the scan-pool helpers), rows and bytes read, memory peak and
    status.
  - **Querying:** read it with `SELECT ... FROM system.query_log`. Each
    tenant sees only its own entries, and top-N by CPU per fingerprint is an
    ordinary `GROUP BY`.
  - **No impact on queries:** recording is bounded and never blocks or fails
    a query.
  - **Settings:** `[observability] query_log`, `query_log_flush_ms`,
    `query_log_retention_days` and `query_log_queue`.
  - **Headers and response body:** query responses carry
    `x-stratadb-query-id`, `-fingerprint`, `-queue-us`, `-parse-us`,
    `-plan-us`, `-exec-us` and `-cpu-us`. The body gains `fingerprint` and
    `stats.cpu_us`.
  - **Library API:** `stratadb_query::execute` now takes a `Catalog`, and a
    `Snapshot` still works.
  - **Thread budget:** the fixed thread count rises from 4 to 6.
- **Layer check and ScanSource seam (ADR-0028).**
  - **Layer check:** `scripts/check_layers.py` compares the crate graph with
    `docs/architecture/layers.toml`. It fails on upward, skip-level and
    forbidden dependencies, on unlisted crates and on stale rules, and runs
    in `scripts/check.sh` and CI (STRATA-ARCH-01-001/002).
  - **ScanSource seam:** the executor now reads segments and memtable
    chunks only through `stratadb_storage::ScanSource`. Storage does the
    pruning, including Bloom and trigram filters, and serves column batches.
    The query crate no longer depends on the segment crate
    (STRATA-ARCH-01-003).
  - **Column types:** they moved to `stratadb_schema::column`; the segment
    crate re-exports them.
  - **Unchanged:** query results, statistics and `EXPLAIN` output. Plans were
    identical and there was no measurable CPU cost (report
    2026-11-26-scan-source-seam).
- **Write path through the I/O engine (ADR-0027).** These now go through
  `stratadb_common::io`, so read and write faults can be injected under the
  real engine:
  - WAL appends, fsyncs, rotation, torn-tail truncation and replay;
  - segment writes;
  - manifest commits;
  - backup copies.

  New engine-level fault tests cover WAL fsync EIO (fail-stop, no
  acknowledged data lost), ENOSPC during flush (retried), manifest fsync
  EIO (fail-stop, recovered from the WAL) and short reads/writes. The
  crash matrix and power-loss simulation are unchanged (0 violations).
  Direct file reads and writes are now banned in the data-path crates.
- **Adaptive group commit** (spec STRATA-SYS-07-004).
  - The WAL sync leader no longer waits when no other writer is expected.
    Under load it waits at most `min(fsync latency, max delay)` and stops as
    soon as its group is complete.
  - On the development laptop, single-writer and 8-writer ingest throughput
    rose by about 50%, low-rate commit latency fell from about 6.1 ms to
    3.8 ms, and the bulk load went from 140k to 217k events/s
    (`benchmarks/reports/2026-11-26-adaptive-group-commit.md`).
  - New settings `[storage] group_commit_max_delay_ms` and
    `group_commit_adaptive`; new metric `strata_wal_group_delay_seconds`.
- `strata doctor storage --dir`: fdatasync p50/p99 of 4 KiB writes and the
  implied commit rate (STRATA-SYS-07-008).
### Fixed
- `strata-bench` closed-loop ingest held its batch-pool lock across
  `write_batch` once the pre-generated batches ran out. That serialised the
  writers and produced second-long false tail latencies. Open-loop ingest,
  used by earlier reports, was not affected.
- **`strata doctor host`** (spec VIII.2): host readiness report.
  - Checks: kernel, transparent huge pages, the 27-value sysctl baseline,
    CPU governor and clocksource, rlimits and cgroup limits, and, with
    `--data-dir`, the data filesystem, mount options and block device.
  - `--json` gives stable keys; the exit code is non-zero on FAIL.
  - Ships `packaging/sysctl.d/90-stratadb.conf` and a `tuned` profile.
  - The server logs host facts at startup.
- **Storage I/O engine (ADR-0027).** Segment, manifest and backup reads go
  through `stratadb_common::io`:
  - Open segment files are cached in an LRU under a descriptor budget
    (`[storage] max_open_files`, default 50% of `RLIMIT_NOFILE`), so the
    segment count is no longer limited by open files.
  - `EMFILE` is recovered by closing cold files, and reopens are
    identity-checked.
  - Short reads are resubmitted. A failed read is retried once and then
    fails the query naming the segment file.
  - The server and CLI raise the soft `RLIMIT_NOFILE` to the hard limit.
  - New `strata_io_*` metrics.
  - A deterministic `SimIo` backend injects short reads/writes, EIO, ENOSPC,
    latency and crash reordering/tearing for tests.
  - Direct file reads are banned by a lint in the data-path crates.
- `strata doctor`'s descriptor check accounts for the segment file cache:
  a low limit now warns about reopen churn instead of failing.
- **Thread inventory and budget (spec STRATA-SYS-03-014/015).**
  - Every engine thread is named `sx-net-NN`, `sx-work-NN`, `sx-blk-NN` or
    `sx-maint` and registered with its role and CPU time.
  - `GET /api/v1/admin/threads` lists them, along with the budget and pool
    state.
  - New metrics: `strata_threads{role}`, `strata_thread_budget`,
    `strata_thread_cpu_seconds{role}` and `strata_blocking_pool_*`.
  - New settings `[limits] net_threads` and `blocking_threads`. The server
    refuses thread plans above `2 × logical_cpus + 32`.
### Changed
- Blocking request work (commits, queries, admin operations) runs on a
  bounded `sx-blk` pool that starts threads on demand up to its maximum,
  instead of tokio's `spawn_blocking` (formerly up to 64 extra threads). A
  full queue fails fast with `resource_exhausted`.
- **Shared scan worker pool.** Queries no longer create scan threads.
  - Pool: one fixed pool of `sx-work-NN` threads (`[limits] scan_threads`)
    with a bounded queue (≤ 2 × workers active). When the pool is busy, the
    query runs the work on its own thread.
  - Contention-aware degree of parallelism: `ceil(est_cpu_ms / 5 ms)` when
    the pool is busy; idle workers are used otherwise, with at most 4 for
    queries under 2 ms (spec STRATA-SYS-01-006/010, 11-008).
  - Under 8 concurrent clients: lower tail latency and up to 1.6× GROUP BY
    throughput (`benchmarks/reports/2026-11-26-scan-pool.md`).
  - Visibility: `stats.scan_workers`, `stats.est_cpu_ms`, EXPLAIN ANALYZE
    "Parallelism", and `strata_scan_pool_*` metrics.
  - The background thread is now named `sx-maint`.
- **Performance measurement system (spec P0, ADR-0026).** These subcommands
  are new; `strata-bench [flags]` (the fixed suite) is unchanged:
  - `strata-bench scenario` runs TOML scenarios
    (`benchmarks/scenarios/`) with a run manifest, raw samples, bootstrap
    CIs, plan assertions and open-loop load (latency from the intended send
    time; `CLIENT_BOUND` detection).
  - `strata-bench compare` detects regressions (Mann-Whitney U, p < 0.01,
    at least a 3% median change, rolling window of 10 runs).
  - `strata-bench ledger` maintains the operator cost ledger
    `perf/cpr_ledger.toml` (CPU ns per unit, 5% + noise rule).
  - New metric families `strata_insert_stage_seconds{stage}` (9 stages) and
    `strata_query_stage_seconds{stage}`.
  - Query responses report `queue_us`, `parse_us`, `plan_us` and `exec_us`,
    and the server logs a structured `query` line.
  - Requirement inventory `docs/project/PERF_INVENTORY.md` for all 416 Part
    VIII–IX requirements, checked by `scripts/check.sh`.
  - `docs/project/RELEASE_DECLARATION.md`.
### Changed
- Release profile: fat LTO, `opt-level = 3`, `panic = "abort"` (spec
  STRATA-SYS-18-001). A panic now exits the process; the service manager
  restarts it and recovery replays the WAL. New `release-checked` profile and
  a nightly job running the tests with it.
- High-cardinality `GROUP BY` of shredded attributes uses 2.95× less CPU
  (query 08, `benchmarks/reports/2026-11-25-raw-group-keys.md`): group-only
  keys are read as validated raw bytes, without per-row allocation; group
  tables keep key bytes only, and keys are decoded once per output group;
  `ORDER BY … LIMIT k` selects the top k instead of sorting every row (and
  ranks aggregate groups before building rows).
- `strata doctor` completes spec §22.3 for a single node. New checks:
  open-file limit vs segment and WAL count, worst-case memory budget vs RAM,
  `--config` validation, TLS certificate expiry (fail when expired, warn
  under 30 days) and key mode, backup age (`--max-backup-age-hours`), and
  `--deep` Bloom/n-gram false-negative verification
  (docs/operations/doctor.md).
- Index lifecycle: `Engine::indexes`/`rebuild_indexes` and `strata indexes
  list|verify|rebuild` — verification checks filters against the rows (no
  false negatives; current vs stale settings), rebuild rewrites stale or
  unsound segments.
- Metrics: latency histograms for ingest acknowledgement (per endpoint),
  queries, WAL fsync and flushes; WAL group-commit size; `queries_total` by
  outcome; query rows/bytes/segments counters (docs/operations/metrics.md).
  No tenant labels (bounded cardinality, no tenant-name disclosure).
- Flat aggregation groups (`hashbrown::HashTable` + key arena, aHash):
  high-cardinality `GROUP BY` uses 2.2× less CPU
  (`benchmarks/reports/2026-11-25-grouping-flat.md`).
- Fuzz targets `cursor`, `sealed` (encryption formats, encrypted WAL recovery)
  and `map_projection`; 10-minute libFuzzer campaigns found no crashes
  (≈ 8.2 M runs); CI fuzz smoke covers all 14 targets.
- Attribute key projection: queries naming specific attribute keys no longer
  decode whole maps (`QueryOptions::enable_map_projection`,
  `strata-bench --no-map-projection`); query 10 of the suite 22× faster.
### Fixed
- Parquet import of a file using a codec this build lacks looped forever
  (every row returned the same read error); read errors now abort the import
  with a clear `unsupported` error. Nested Parquet columns are imported as
  JSON structure instead of debug strings.
### Added
- Parquet import of snappy/gzip/lz4 files (pure-Rust codecs) and independent
  interop verification against pyarrow and DuckDB (`scripts/parquet_interop.sh`,
  CI job `parquet-interop`, fixtures `tests/fixtures/parquet-interop`).
- Parquet export/import in `strata` (ADR-0025): `export --format parquet`
  (events, row group per page, atomic rename), `ingest` of `*.parquet` (exact
  timestamp conversion, aliases, extra columns → attributes); optional
  `parquet` cargo feature (default on, CLI only).
- Parallel segment scans for sorted and aggregate queries with partial
  aggregation, ordered merge and query-wide budgets
  (`QueryOptions::parallelism`, `strata-bench --no-parallel`); 2.2–2.6× on
  multi-segment queries (`benchmarks/reports/2026-11-25-parallel-ab.md`).
- Encryption at rest (ADR-0024): `stratadb-crypto` (ring AES-256-GCM +
  HKDF), KEK file provider, KEYRING of wrapped data keys, sealed segment and
  manifest containers, encrypted WAL segments, KEK/DEK rotation
  (`strata keys generate|status|rotate-kek|rotate-dek`), encrypted backups,
  `--key-file` / `STRATADB_KEY_FILE` / `[encryption] key_file`, `strata
  upgrade` encrypts existing plaintext segments. Formats:
  docs/storage-format/encryption-v1.md; runbook docs/runbooks/encryption.md.
- Allocation-free grouping: group keys encoded from column data by reference
  into a reused buffer (byte-identical keys, property-tested). Group-by queries
  1.3–3.0× faster (`benchmarks/reports/2026-11-25-grouping.md`).
- `strata export` (NDJSON/CSV, events or row query, paginated snapshot,
  fsynced checkpoints and `--resume`, never overwrites), idempotent resumable
  `strata ingest --import-id` with `--report`, and `strata shell`
  (docs/operations/export-import.md). `stratadb_schema::json::event_to_json`
  is the property-tested inverse of the ingest mapping.
- Trigram (ngram) filters for substring search (F-005, ADR-0005): segment
  footer extension tag 3 over `body` (and `storage.ngram_attribute_keys`)
  prunes segments for `LIKE`/`ILIKE`; `ngram(body)` in `indexes_used`;
  `strata-bench --no-ngram`. A/B: absent substring 3.0 ms → 3 µs, +0.17 %
  storage, +11 % flush (`benchmarks/reports/2026-11-25-ngram-ab.md`).
- Power-loss simulation (`stratadb_common::simfs`, feature `simfs`): crash
  images around every fsync, materialized as lost/torn/reordered sector and
  lost-rename states; `stratadb-storage/tests/power_loss_sim.rs` recovers
  2 428 states across `sync`/`group_commit`/`async` with zero violations.
### Changed
- **WAL format v2** (reads v1): frames carry `synced_through`, letting recovery
  truncate an un-synced tail that power loss persisted out of order instead of
  refusing to open (found by the simulation). v1 segments are replayed and never
  appended to. All data-file fsyncs go through `fsutil::sync_file`.
- Vectorized `WHERE` evaluation: typed column kernels over selection vectors,
  `LIKE` compiled once, severity predicates via lookup table; scalar fallback
  for other shapes; `QueryOptions::enable_vectorized` and `strata-bench
  --no-vectorize`. A/B: 1.2–3.5× on filtered suite queries
  (`benchmarks/reports/2026-11-25-vectorized-ab.md`).
- Stable keyset pagination for row queries (ADR-0023): `execute_page`, HTTP
  `page_size` / `cursor` request fields and `next_cursor` in responses, SDK
  helpers (`query_page`/`query_pages`, Python `query_pages`, Go `QueryPage` /
  `QueryAllPages`). Cursor-based segment pruning (`segments_pruned_cursor`).
- Workspace, toolchain pin, lint policy (`unsafe` forbidden).
- `stratadb-common`: error model with kinds/retryability, CRC-32C, bounded
  binary codec, durable filesystem helpers, tenant IDs, RFC 3339 time, failpoints.
- `stratadb-schema`: canonical event, typed values, validation limits, JSON
  mapping, event encoding v1.
- `stratadb-wal`: WAL format v1, async/sync/group-commit durability,
  recovery with fail-closed corruption policy, safe reclamation.
- `stratadb-segment`: segment format v1 (provisional), per-chunk checksums, verify.
- `stratadb-storage`: engine with memtable, flush protocol, manifest v1,
  orphan cleanup/quarantine, tenant-scoped snapshots, backpressure.
- `stratadb-query`: StrataQL v0 parser, planner (projection + segment
  pruning), executor with budgets, EXPLAIN/EXPLAIN ANALYZE.
- `strata` CLI: init, ingest, query, flush, segments list/verify, status.
- Process-crash test matrix (15 points), power-loss model tests, golden v1
  compatibility fixture, property tests, ADRs 0001–0017.
- `strata-server`: HTTP API v1 (ingest, query, health, ready, version,
  metrics) with API-token auth, RBAC permission checks, tenant-from-token,
  bounded concurrency, body limits, loopback-by-default (ADR-0018).
- Idempotency keys (ADR-0019), compaction and retention with durable obsolete
  lifecycle (ADR-0020), verified backup/restore (ADR-0010); CLI and HTTP admin endpoints.
- TLS for the HTTP listener (ADR-0021), hash-chained audit log (ADR-0022),
  disk free-space reserve admission control.
- `strata upgrade`: dry run, verified pre-upgrade backup, crash-safe segment rewrite.
- Token hot reload, per-tenant ingest-rate and storage quotas, JSON structured logs with request ids.
- OTLP/HTTP protobuf (hand-written bounded decoder, protoc-verified) and interop with the official OTel Go exporter.
- Segment format v3: shredded hot attribute columns (RFC-0002): attribute queries 2.6–4.5× faster, segments −12 %.
- `strata doctor`: read-only diagnostics (formats, permissions, disk, WAL, segments, Bloom, audit chain).
- Segment format v2: per-chunk LZ4 compression (RFC-0001); v1 remains readable and is upgraded by compaction.
- Query status/cancellation endpoints, OpenAPI 3.1 document, fuzz harness (stable mutation + cargo-fuzz).
- Python and Go SDKs (standard library only) with conformance tests against a real server.
- Rust SDK `stratadb-client` (retries with stable idempotency keys, gzip, TLS CA, cancellation, metrics hook).
- TOML configuration with env/flag precedence and `strata-server config`; `healthcheck`; Docker/compose/systemd files.
- OTLP/HTTP JSON logs endpoint (`/v1/logs`) and gzip request bodies with decompression-bomb limits.
- Per-segment Bloom filters (F-003) with EXPLAIN/`indexes_used` reporting and an A/B benchmark report.
- `stratadb-testkit` seeded dataset generator (7 profiles) and `strata-bench`
  harness; first internal baseline report (no claims).
