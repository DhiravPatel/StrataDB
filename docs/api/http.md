# HTTP API v1 (`strata-server`)

Base path `/api/v1`. JSON bodies. TLS: start with `--tls-cert cert.pem
--tls-key key.pem` (required for non-loopback addresses unless the explicit
insecure flag is given; ADR-0021). Security-relevant calls are recorded in
the audit log (ADR-0022). All data endpoints require
`Authorization: Bearer <token>`; the tenant is taken from the token.
OpenAPI 3.1 document: [openapi.json](openapi.json) (a test asserts that it lists exactly the
operations the server routes, and that each path appears on this page).

| Method | Path | Permission | Notes |
|--------|------|------------|-------|
| GET | `/health` | none | liveness: process is serving |
| GET | `/ready` | none | 200 when the engine is healthy and the server is `READY` or `DEGRADED`; 503 when the engine has failed (`"status":"failed"`) or the server is starting or draining (`"status":"unavailable"`). `"state"` is the server lifecycle state (spec IX.22.7); `"device"` is `{state, reason, fsync_baseline_p99_s, read_baseline_p99_s}` (reason `fsync` or `read` when `DEGRADED`; ADR-0061) |
| GET | `/version` | none | server and API versions, and `formats`: the versions this server writes of the `wal` (follows `[storage] wal_format_version`), `segment`, `manifest` and `event_encoding` formats |
| POST | `/ingest/batch`, `/ingest` | `ingest` | NDJSON (default) or `application/json` object/array |
| POST | `/v1/logs` (no `/api/v1` prefix) | `ingest` | OTLP/HTTP logs, protobuf or JSON; gzip and `Idempotency-Key` as for `/ingest`; own response and error format: [otlp.md](otlp.md) |
| POST | `/query` | `query` | `{"query", "timeout_ms"?, "max_rows"?, "query_id"?, "database"?: "default", "page_size"?, "cursor"?}`; unknown fields → 400; response includes `query_id` |
| GET / DELETE | `/query/{id}` | `query` | status / cancel a **running** query of the caller's tenant (others' ids → 404); a cancelled query fails with `cancelled` |
| GET | `/metrics` | `cluster.read` | Prometheus text format (series: docs/operations/metrics.md) |
| POST | `/admin/compaction` | `cluster.admin` | runs compaction passes until nothing is left to merge. With a read or CPU budget (ADR-0071) it waits for it between merges, and ends with `"paused": true` when a flush is due meanwhile: call again for the rest |
| GET | `/admin/compaction/throttle` | `cluster.read` | the background rewrite throttle (ADR-0059): `configured` (`null` = automatic, 0 = unlimited), `base_rate`, `boost`, `rate` in force, measured `device_write_bandwidth` and `samples`, `bytes`, `waits`, `wait_seconds`, `bypassed_for_foreground`, `bypassed_for_close` |
| PUT | `/admin/compaction/throttle` | `cluster.admin` | `{"max_write_bytes_per_sec": n \| null}`: set the rate live (0 = unlimited, 1 MiB/s–1 TiB/s, `null` = automatic); audited; not persisted (a restart applies the configuration) |
| POST | `/admin/backup` | `backup.create` | `{"name": "<[A-Za-z0-9_-]{1,64}>"}`; requires `--backup-dir`; 409 if the name exists; 400 if it is a symbolic link, or `--backup-dir` is inside the data directory. Refused before anything is copied, and a backup that fails deletes what it copied. Messages name no path of the server; its log does |
| GET / PUT / DELETE | `/retention` | `retention.manage` | caller's tenant only; PUT `{"max_age_days": n, "hold": bool}` |

Restore is offline only (`strata backup restore`).

## Ingest response
```json
{"accepted": 2, "rejected": 1, "errors": [{"index": 1, "error": "invalid_input", "message": "…"}],
 "commit_seq": 17, "durability": "wal_synced", "visible_to_queries": true,
 "flushed_to_segments": false, "replicated": false}
```
All valid records of one request commit **atomically** as one WAL batch;
invalid records are reported by 0-based index (first 100) and never stored.
If no record is valid: `422`, with the same `errors`. Durability fields state exactly which boundary
was reached (spec §2.1); `wal_written` in async mode.

## Idempotent retries
Send `Idempotency-Key: <1–128 visible ASCII>`; scope is per tenant, window
24 h (≤ 100 000 keys of all tenants, each of which keeps its fair share; both
configurable). A byte-identical retry returns
the original `commit_seq`/`accepted` with `"duplicate": true` and stores
nothing; the same key with a different body → `409 already_exists`; a retry
while the first attempt is still committing → `503` (retry). Survives restarts
and flushes. Beyond the window/capacity, delivery is at-least-once. The exact
guarantee: [ingestion.md](ingestion.md#retries-without-duplicates).

## Query response
`{"columns": [...], "rows": [{col: value}], "explain": null|text, "partial": false, "next_cursor": null|string, "stats": {...}}`.
`stats` includes `sources_from_metadata` (segments and memtable windows
answered from metadata without reading columns, e.g. a plain `count(*)`;
ADR-0037), `scan_workers` (workers that scanned segments) and
`est_cpu_ms` (the estimate that set the degree of parallelism), and the phase
decomposition `queue_us`, `parse_us`, `plan_us` and `exec_us` (spec VIII.1.4; `queue + parse + plan + exec ≤ elapsed_ms`,
and the remainder is serialization), plus `cpu_us`: the CPU time of the
query, counting the executing thread and the scan-pool workers that helped.
The body also carries `fingerprint`, the query's normalized 64-bit hash (16 hex
digits; literals replaced, whitespace and keyword case ignored).

**Streaming** (`"stream": true`; spec STRATA-SYS-06-002, ADR-0047):
- **When it streams:** once a result exceeds one block of 4096 rows (for a
  query that continued on disk, one block or 1/16 of its memory limit).
  - The response is a 200 at once, with chunked transfer encoding and
    `x-stratadb-streamed: true`.
  - Rows are sent while the query runs: unsorted row queries as they are
    found, sorted and aggregate queries in blocks after computing.
- **Body:**
  `{"columns", "explain": null, "fingerprint", "next_cursor": null, "paginated": false, "query_id", "rows": [...], "partial": false, "stats": {...}}`.
  `stats` comes last and adds `rows_streamed`.
- **When it does not stream:** results that stay under one block, and
  errors before the first block, are answered exactly as without
  streaming, with the usual status codes.
- **Errors after rows were sent:** the status is already 200, so the body
  ends with `"partial": true`, an `"error"` object (as in error responses)
  and `"stats": null`. Clients must check `partial`.
- **Backpressure:** at most 16 encoded blocks are queued per query. A slow
  client pauses the query. A client that disconnects, or stops taking data
  (see [Limits](#limits-defaults)), cancels it. One that needs longer than the
  query timeout (at least `write_stall_timeout_ms`, 30 s) to take a single block
  ends it with `timeout`.
- **Restrictions:** not with `page_size`/`cursor`. The timing headers
  (`x-stratadb-exec-us`, ...) are not sent, because the values are in
  `stats`.

**Encoding** (ADR-0044):
- **Values:** timestamps are RFC 3339 strings with 9 fractional digits,
  bytes are lowercase hex, and floats use the shortest round-trip form
  (non-finite floats are `null`).
- **Rows:** missing values are omitted from a row, keys are in sorted
  order, and the body has an exact `Content-Length`.
- **Where it happens:** rows are encoded on the blocking pool, column by
  column, and the time is counted in the `serialize` stage.

**Work classes and admission** (spec VIII.11, ADR-0036):
- **Classes.** Each query has a class: `interactive` (estimated < 100 ms of
  CPU), `normal`, or `batch` (≥ 10 s). The estimate comes from metadata at
  plan time. An operator may assign a tenant's class
  (`[workload.tenant_classes]`). A request may lower its own class with
  `"workload_class": "normal" | "batch"`, but can never raise it.
- **Reported class.** `stats.class` is the class at admission;
  `stats.final_class` is the class at the end. A query running past twice
  its class budget is demoted one class.
- **Queueing.** A query without a free slot waits in a bounded fair queue:
  class weight, then tenant, then arrival order. While it waits:
  - `GET /api/v1/query/{id}` reports `"state": "queued"`, the class and an
    approximate `queue_position` (0 = next);
  - `DELETE` cancels it.
- **Refusals.**
  - A full queue, or a wait beyond `queue_timeout_ms` (5 s by default, at
    most the query timeout), gives `429` with
    `{"code": "TOO_MANY_QUERIES", "retry_after_ms": n}` and `Retry-After`.
  - Severe memory pressure (Linux PSI) gives `503 SERVER_OVERLOADED` to
    non-interactive queries.

Every query response also carries these headers, error responses included
(STRATA-SYS-11-006):
- `x-stratadb-query-id` and `x-stratadb-fingerprint`;
- `x-stratadb-queue-us`, the wait for a worker;
- on success, `x-stratadb-parse-us`, `x-stratadb-plan-us`,
  `x-stratadb-exec-us` and `x-stratadb-cpu-us`, all in whole microseconds.

Each successful query is also logged as a structured `query` event (target
`query`) with these timings, the fingerprint, the rows scanned and returned,
and the bytes read. It contains no SQL text or values.

### System tables
`GET /metrics`, `/admin/snapshots` and `/admin/workload` can also be read with
queries, as `system.metrics`, `system.snapshots` and `system.workload_stats`;
`system.parts` has the caller's segments, `system.build_info` the numbers of
`/version` and `system.columns` the columns of every table. A table needs
`query`, and the permission of its endpoint: without it the query fails like the
endpoint, with `403`. See [system tables](../query-language/system-tables.md).

### `system.query_log`
Every query is recorded once, whether it succeeded or failed (including one
rejected for concurrency). Unauthenticated requests are not recorded. Read the
log with an ordinary query: `SELECT ... FROM system.query_log`.
- **Scope:** each tenant sees only its own entries.
- **Schema:** the event schema, so pruning, aggregation, `ORDER BY` and
  pagination work as for `logs`. Each entry is one row:
  - `event_time`: when the request arrived;
  - `event_id`: the query id;
  - `service`: `strata`;
  - `severity`: `INFO` if the query succeeded, `ERROR` if it failed;
  - `body`: the normalized query text, with literals replaced by `?`, so
    values a query names are not copied into the log;
  - `attributes`: the measurements, listed below.
- **Always present:** `query_id`, `fingerprint`, `status` (`ok` or the error
  kind), `queue_us`, `elapsed_us`, `serialize_us` and `result_rows`.
- **Present when the query ran:**
  - the table read: `table`;
  - phase timings and CPU: `parse_us`, `plan_us`, `exec_us`, `cpu_us`;
  - work done: `rows_scanned`, `rows_matched`, `rows_materialized` (rows
    read in full, see `stats.rows_materialized` below), `bytes_read`,
    `segments_total`, `segments_scanned` and `memory_rows_scanned`;
  - resources: `memory_peak`, `memory_reserved_peak`, `scan_workers` and
    `distinct_values_held`;
  - results that are estimates: `top_k_estimated`;
  - temporary files of a query over its memory limit, all 0 when it stayed in
    memory: `spill_bytes`, `spill_partitions`, `spill_runs` and `spill_us`.
- **Estimates:** `est_rows` and `est_cpu_ms` once the query was planned,
  `est_rows_matched` and `est_groups` when the filter and the groups were
  estimated. `q_error`, `q_error_matched` and `q_error_groups` are there when
  there is an actual count to compare with: never for `EXPLAIN`.
- **Entries of an older release** keep the attributes they were written
  with. One that came later (`rows_materialized` and `spill_bytes` did) is
  missing from them, not 0: the row object omits it, `attributes['rows_materialized'] IS MISSING`
  finds these entries, and `count(...)`, `sum(...)` and `avg(...)` of it skip
  them.
- **Write timing:** entries are written every `[observability]
  query_log_flush_ms` (default 7.5 s), so a crash loses at most that
  interval's entries. Recording never blocks or fails a query: when the
  queue is full, entries are dropped and counted
  (`strata_query_log_dropped_total`).

Top fingerprints by CPU:
```sql
SELECT attributes['fingerprint'] AS fp, count(*) AS n, sum(attributes['cpu_us']) AS cpu_us
FROM system.query_log WHERE event_time >= TIMESTAMP '2026-11-26T00:00:00Z'
GROUP BY attributes['fingerprint'] ORDER BY cpu_us DESC LIMIT 10
```
Missing values are **omitted** from row objects; null is JSON `null`.
Duplicate column names get `#2`, `#3` suffixes. Timestamps are RFC 3339 strings.

## Pagination
Row queries can be read page by page (ADR-0023). Send `page_size` (capped at
`max_rows`) on the first request; while the response carries a non-null
`next_cursor`, send the **same `query` text** again with `"cursor": next_cursor`.

- Rows are ordered by the query's `ORDER BY`, then by commit order; without
  `ORDER BY` the order is commit (ingest) order.
- Pages never overlap. Every row acknowledged before the first page (and not
  since removed by retention) is returned exactly once; rows committed after
  the first page never appear. Flushes and compaction between pages are safe.
- `LIMIT` bounds the total across pages.
- Cursors are opaque, bound to the tenant and query text, and do not expire;
  a cursor for another query or tenant, or an edited cursor, → `400`.
- Aggregate, `SELECT DISTINCT` and `EXPLAIN` queries are not paginated, their
  results being bounded: `page_size` is ignored (`"paginated": false`) and the whole result
  returned. Sending a `cursor` with one gives `400`.

**Disconnected clients.** A query whose client disconnects before the response
is cancelled, streamed or not, running or still queued. It frees its slot and
is recorded in `system.query_log` and the metrics as `cancelled`.

## Errors
`{"error": "<kind>", "message": "...", "retryable": bool}`; retryable errors
carry `Retry-After: 1`. Status mapping: invalid_input/unsupported 400,
unauthenticated 401, permission_denied 403, request body not received in time
408 (`timeout`), payload too large 413 (`invalid_input`),
no valid records 422, resource_exhausted 429, unavailable/indeterminate 503,
timeout 504, corruption/io/internal 500 (details logged server-side only).

The `message` of a query with a syntax error contains
`syntax error at offset N (line L, column C): `. `N` counts bytes from 0
([grammar](../query-language/grammar.md#error-messages)).

Decide on `retryable`, not on the status: a `429` says `"retryable": false`
(and has no `Retry-After`) when the query alone is over a limit, because the
same query would meet it again. These limits are:
- result rows (`max_rows`): add a `LIMIT` or paginate;
- rows scanned: narrow the time range or add filters;
- memory, when the query by itself needs more than its own limit, its tenant's
  quota or the query pool (see `GET /api/v1/admin/memory` below).

On the ingest endpoints the status is enough: 408, 429 and 503 are retryable,
anything else is not. An ingest request that by itself needs more memory than the
ingest region has gets `413`, not `429`: send smaller batches. All causes are in
the table in [ingestion.md](ingestion.md#refused-requests).

## Limits (defaults)
Body 8 MiB · query text 64 KiB, expressions nested 64 deep
([grammar](../query-language/grammar.md)) · 32 concurrent ingest requests ·
16 concurrent queries (interactive 16, normal 12, batch 4; up to 64 more wait in
the queue, then 429) ·
query timeout ≤ 60 s · ≤ 100 000 result rows · 10 failed logins/s per client (→ 429).

A **client** is an IPv4 address or an IPv6 /64 network. Behind a reverse proxy
listed in `[security] trusted_proxies` it is the address the proxy reports in
`X-Forwarded-For`; from any other peer that header is ignored (ADR-0068).

Failed logins:
- A client's failed logins beyond 10 in a second get `429` instead of `401`. A
  valid token is never refused because of them, not even from the same address.
- Those beyond the limit, and beyond 50/s over all clients, get no audit record of
  their own. They are counted in one `auth_failure_suppressed` record per second,
  with the clients that had the most. Permission denials (403) beyond 50/s are
  counted the same way per token and permission (ADR-0022).

Refusals before the body:
- Token and permission are checked before the request body is read. A `401`, `403`
  or `429` for them, and a `413`, come with `Connection: close` while a body is
  still outstanding.
- Send `Expect: 100-continue` with a large body to be refused before sending it.
- The token is checked again when the body has arrived, so a slow body does not
  prolong the use of a revoked or expired one.

Connections (the limits are set in `[limits]`, see
[configuration](../operations/configuration.md)):
- **Open connections:** 10 000 (`max_connections`), and at most a
  quarter of the soft `RLIMIT_NOFILE`. Further clients wait until one closes.
  Over TLS, about 320 of them wait after their handshake; the rest are
  disconnected.
- **Per client:** a quarter of the above (`max_connections_per_client`). Further
  connections of that client are closed at once, without a response. Loopback
  addresses and trusted proxies are exempt.
- **Request head:** 75 s from its first byte, or from the start of the connection
  (`head_timeout_ms`).
- **Keep-alive:** a connection without a new request is closed 75 s after the
  previous response (`keep_alive_timeout_ms`). Clients and proxies that reuse
  connections need a shorter idle timeout.
- **Request body:** 120 s to arrive (`body_timeout_ms`), else `408` (`503` on
  `/v1/logs`, because OTLP exporters do not repeat a `408`).
- **Response:** a client that takes no data for 30 s is disconnected
  (`write_stall_timeout_ms`). What it took before extends this, at 8 KiB
  per second and up to 90 s, so reading 8 KiB/s on average is enough for this limit.
  A streamed query also ends at its query timeout, and when one block takes too
  long (see Backpressure under [Query response](#query-response)).
- **Shutdown:** on SIGTERM the server stops accepting and gives open requests
  30 s (`[limits] shutdown_timeout_ms`). It then closes their connections and
  cancels their queries.

## Tokens
`strata-server token create --data-dir D --tenant T --permissions ingest,query [--ttl-days N]`
prints the token once. `token list`, `token revoke --id`. The running server
**hot-reloads** the token file (checked at most every 2 s), so creation,
revocation and rotation need no restart; a corrupt file is not applied (the
previous tokens stay active) and the failure is logged.

## Quotas (per tenant)
Configured in `[quotas]` (defaults) and `[quotas.tenants.<id>]` (overrides):
`ingest_events_per_sec` + `ingest_burst_events` (token bucket; exceeding it →
`429` whose `Retry-After` is the time until the batch fits; a single batch
larger than the burst → `400`) and
`storage_bytes` (segments + memtable; exceeding it → `429` until retention or a
higher quota frees space). Counted in `stratadb_quota_rejections_total`.

## Correlation and logs
Every response carries `x-request-id` (a client-supplied id matching
`[A-Za-z0-9_-]{1,64}` is kept, anything else is replaced). The server writes
JSON logs to stderr (`STRATADB_LOG`, default `info`): engine events plus one
`access` line per request (method, path, status, latency, request id; never
headers, bodies or credentials).

### `GET /api/v1/admin/memory` (cluster.read)
The memory budget and its regions, plus the live accounting tree (ADR-0030):
- `plan`: the byte limits: `budget`, `source` (`cgroup memory.max`,
  `cgroup memory.high`, `cgroup v1 memory.limit_in_bytes`, `physical` or
  `max_server_memory_bytes`), `control`, `ingest`, `cache`, `background`,
  `query`, `cache_min`, `query_elastic` (the query pool's limit: `query`
  plus the cache region above `cache_min`), `per_query`,
  `pressure_watermark`;
- `tracked_bytes`: the total held;
- `cache_pool` (ADR-0058): `stats` (`caches`, `min_bytes`,
  `capacity_bytes`, `budget_bytes`, `held_bytes`, `reclaims` and
  `reclaimed_bytes` on demand, `pressure_shrinks` and `pressure_bytes`) and
  `caches`, a list of `{name, held_bytes, budget_bytes, capacity_bytes}`
  (`column`, `query_log_column`, `partial`, `result` when enabled);
- `pressure`: the last 1 s reading: `under_pressure`, `cgroup_current`,
  `cgroup_working_set` (`memory.current − inactive_file`), `cgroup_limit`,
  `psi_some_avg10`, `calm_ticks`;
- `tree`: `{name, used, peak, limit, children}` from `process` down to
  `query/tenant:<id>/query:<id>/exec`.

Tenants appear by name here, which is why it needs an operator token.

A query refused for memory gets `429 resource_exhausted`. It is retryable when
it would fit once other queries finish, and not when the query by itself is
over the limit that refused it. The message starts with
`MEMORY_LIMIT_EXCEEDED` and names:
- the tracker path that refused it, with its limit and usage;
- the requested bytes;
- the top 5 consumers. Other tenants appear only as `<other>`.

With `[limits] spill_max_bytes_per_query` set, a `GROUP BY` or `ORDER BY`
continues on disk instead (ADR-0066). It can still be refused with `429`:
- `SPILL_LIMIT_EXCEEDED` naming `limits.spill_max_bytes_per_query`: the query
  needs more temporary disk space than one query may use; not retryable;
- `SPILL_LIMIT_EXCEEDED` naming `limits.spill_max_bytes_total`, or
  `SPILL_DISK_RESERVE`: other queries, or the database, need the space now;
  retryable;
- "the sorted result itself does not fit in memory": ask for it with
  `"stream": true`, in pages, or with a `LIMIT`.

### `GET /api/v1/whoami` (any valid token)
`{"tenant", "token_id", "permissions": [...], "expires_ms"}` for the
calling token. The secret is never returned.

### `GET /api/v1/schema` (query)
`{"tables": [{"name", "enabled", "description", "requires"?, "columns": [{"name", "type", "description"}], "attribute_keys": [{"key", "scope", "rows"}], "attribute_keys_truncated"}]}`
for `logs`, `system.query_log` and the other
[system tables](../query-language/system-tables.md).
- **System tables other than `system.query_log`:** `requires` is the permission
  a table needs besides `query`, and `enabled` is false when the token lacks it.
  They have no attribute keys.
- **Attribute keys:** the caller's attribute (`scope: "attributes"`) and
  resource (`"resource"`) keys, with the rows of the flushed segments that
  hold them.
- **Bounded:** at most 500 per scope, most common first, read from segment
  metadata (no scan).

### `GET /api/v1/queries` (query)
The caller's queued and running queries:
`{"queries": [{"query_id", "state", "class", "queue_position"?, "elapsed_ms", "fingerprint", "cancel_requested"}]}`.

### `GET /api/v1/admin/backup` (backup.create)
`{"enabled", "backups": [{"name", "created_unix_ms", "bytes", "rows", "segments"}], "truncated"}`:
- backups under `--backup-dir`, newest first, at most 200; one that is still
  being written, or was killed (`<name>.tmp`), is not listed;
- `enabled: false` without `--backup-dir`.

### `GET /api/v1/admin/caches` (cluster.read)
The plan cache:
- one plan serves every query with the same tokens: white space, comments and
  the case of keywords and function names do not matter; literals, names and
  the case of output aliases do;
- `hits`, `misses`, `insertions`, `evictions`, `entries`, `bytes`, the
  capacities, and `hit_p99_us`;
- `top_fingerprints`: the 100 most looked-up query shapes, with
  `normalized` text, hits, misses and `hit_ratio`.

Query responses report `stats.plan_cache` (`hit`/`miss`), `est_rows` (rows
the query was expected to scan: those of the sources neither ruled out nor
answered from metadata, so 0 for a plain `count(*)`) with its `q_error`
against `rows_scanned` plus `rows_from_cache`, cardinality estimates per
operator (ADR-0049: `est_rows_matched`, rows counted from metadata included,
and `est_groups` with their `q_error_matched` / `q_error_groups`, null when a
`LIMIT` or a cache cut the actual count short; `est_coverage`, the share of
rows estimated from their segment's own value distributions or counted from
metadata; `estimate_us`). A q-error is `max(estimated/actual,
actual/estimated)` with counts below 1 taken as 1; all three are null for
`EXPLAIN`, which runs nothing. Further:
`rows_materialized` (rows read in full by late materialization, ADR-0063: of
the rows in `rows_scanned`, those the filter and the top-k bound left; 0 when
the query was not read in stages, as `EXPLAIN` shows, and all its columns
were read for every scanned row),
`distinct_estimated` (how many `approx_count_distinct` results are
HyperLogLog estimates rather than exact; 0 means all exact; ADR-0050),
`args_in_place` (aggregate argument sources read without per-row
evaluation, one per batch and aggregate; ADR-0051/0052),
`quantile_estimated` / `quantile_folded` (how many `approx_quantile`
results are estimates within 1% relative error, and how many of those had
folded bins, which voids the bound for the smallest magnitudes; 0 means
exact; ADR-0056),
`distinct_values_held` (the different values the `count(DISTINCT x)` results
hold in memory, summed over groups; ADR-0064), `top_k_estimated` (how many
`approx_top_k` results are estimates because their group has more different
values than counters; 0 means all exact; ADR-0065),
`groups_presized` (groups the aggregation tables were sized for from
`est_groups` before the scan, summed over the final table and per-segment
partials; 0 when none was; ADR-0055),
`sources_skipped_by_order`, `column_cache_hits`,
`segments_pruned_stats` (segments ruled out by column statistics) and
`sources_skipped_by_bound` (segments not read because they cannot beat the
top-k bound; ADR-0048), `result_from_cache` / `result_cache_age_ms` (the whole result came from
the result cache: request `"use_query_cache": true` with optional
`"query_cache_ttl_ms"`, default 60000, at most 3600000, when the server has
`[limits] result_cache_bytes`; ADR-0046), `partials_from_cache` /
`rows_from_cache` (segments whose aggregate
partial came from the partial cache, and the rows not rescanned; ADR-0045),
`sort_runs_merged` (sorted segment runs merged) and `topk_rows_skipped`
(rows of an `ORDER BY ... LIMIT` beaten by the shared top-k bound before
being built), and for a query that outgrew its memory limit and continued on
disk (`[limits] spill_max_bytes_per_query`; ADR-0066) `spill_bytes` (written to
temporary files), `spill_partitions` (parts the groups were aggregated in),
`spill_runs` (sorted runs) and `spill_ms` (time in file reads and writes,
summed over the workers); all are 0 for a query that stayed in memory. The
`column_cache` object (present when `[storage] column_cache_bytes` > 0)
reports the decoded column cache's hits, misses, bytes and protected
entries.

### `GET /api/v1/admin/snapshots` (cluster.read)
Open snapshots of the main (`logs`) and query log engines (spec
STRATA-SYS-17-005):
- each snapshot: `id`, `tenant`, `created_unix_ms`, `age_ms`, `holder`
  (`query:<id>` for queries), `segments`, and the
  `obsolete_segments_pinned` / `obsolete_bytes_pinned` it keeps alive;
- totals: `obsolete_segments`, `obsolete_bytes`, `disk_total_bytes`,
  `obsolete_ratio`, and `warn`, true above 10% of the disk.

Tenants appear by name, which is why it needs an operator token.

### `GET /api/v1/admin/workload` (cluster.read)
Workload classes and admission (spec VIII.11.4, STRATA-SYS-11-010):
- totals: `max_concurrent_queries`, `running`, `queued`, `queue_max`,
  `cpu_utilization` (process CPU over the effective capacity, a fractional
  cgroup quota included; 1 in an interval the quota throttled the process),
  `cpu_throttled_intervals_total`, `batch_adjustments_total` (AIMD steps), and the PSI
  readings `pressure_cpu_some_avg10` and `pressure_memory_full_avg10`
  (`null` without PSI);
- per class (`interactive`, `normal`, `batch`): `slots` (batch adapts),
  `configured_slots`, `running`, `queued`, admission outcome counters,
  `demoted_total`, `arrival_rate`, `mean_service_ms`, `utilization`
  (arrival rate × mean service / slots, as in Little's law),
  `queue_wait_p99_ms` and `cpu_seconds_total`.

If a class's `utilization` approaches 1, its queue grows without bound.
Raise its slots or reduce service time.

### `GET /api/v1/admin/threads` (cluster.read)
The thread inventory, StrataDB's equivalent of the spec's `system.threads`
(STRATA-SYS-03-014). Response fields:
- `logical_cpus` (what the OS reports), `effective_cpus` (what pools are
  sized from) and `budget` (`2 × effective_cpus + 32`);
- `cpu` (STRATA-SYS-02-027/028, ADR-0057): `host` (affinity CPUs),
  `effective`, `capacity` (fractional quota included), `source`
  (`host`, `cgroup cpu.max` or `cgroup cpuset`), `cgroup`
  (`dir`, `cpu_quota`, `cpuset_cpus`, `memory_max`, `memory_high`,
  `io_max` as `{device, rbps, wbps, riops, wiops}`; `null` fields are
  unlimited) and `throttling` (`nr_periods`, `nr_throttled`,
  `throttled_seconds` from `cpu.stat`; `null` without cgroup v2);
- `registered`;
- `os_threads` and `untracked` (Linux only, otherwise `null`);
- `within_budget` and `by_role`;
- `pools.scan` and `pools.blocking`;
- `threads`: a list of `{name, role, cpu_seconds, cpu_age_ms, affinity}`.

Each thread records its own CPU time, so `cpu_age_ms` gives the age of the
figure.
