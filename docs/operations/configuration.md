# Configuration

`strata-server serve --config strata.toml` (or `STRATADB_CONFIG`). Precedence:
**flag > environment variable > file > default**. Validate without starting:
`strata-server config --config strata.toml` prints the effective settings
(no secrets) or exits non-zero with the first error.

| Key | Env | Default | Notes |
|-----|-----|---------|-------|
| `config_version` | — | required (`1`) | unknown versions rejected |
| `data_dir` | `STRATADB_DATA_DIR` | required | owner-only permissions |
| `listen` | `STRATADB_LISTEN` | `127.0.0.1:7070` | non-loopback requires `[tls]` |
| `durability` | `STRATADB_DURABILITY` | `group_commit` | `async` \| `sync` \| `group_commit` (ADR-0009) |
| `[tls] cert`, `key` | `STRATADB_TLS_CERT`, `STRATADB_TLS_KEY` | none | PEM; both or neither |
| `[limits] max_body_bytes` | flag only | 8 MiB | |
| `[limits] max_decompressed_bytes` | — | 32 MiB | gzip bomb protection |
| `[limits] max_connections` | — | 10 000 | open client connections (1–1 000 000; at most a quarter of the soft `RLIMIT_NOFILE`); further clients wait for a free one, and a warning is logged |
| `[limits] shutdown_timeout_ms` | — | 30 000 | time open requests get to finish after SIGTERM; then their connections are closed and their queries cancelled. Allow at least 10 s more, plus the final flush, in the service manager (systemd `TimeoutStopSec`, 60 s in the unit provided; `docker stop`, 10 s by default; Kubernetes `terminationGracePeriodSeconds`, 30 s by default) |
| `[limits] max_concurrent_ingest` / `max_concurrent_queries` | — | 32 / 16 | ingest: excess → 429. Queries: the global limit over all classes; beyond it queries wait in the `[workload]` queue |
| `[workload] interactive_slots` / `normal_slots` / `batch_slots` | — | all / 3/4 / 1/4 of `max_concurrent_queries` | concurrent queries per class (spec VIII.11, ADR-0036); batch is adapted by the AIMD controller between `batch_slots_min` (1) and this value |
| `[workload] queue_max` / `queue_timeout_ms` | — | 64 / 5000 | queries waiting for a slot (all classes); longest wait (also bounded by the query timeout). Beyond either → 429 `TOO_MANY_QUERIES` with `retry_after_ms` |
| `[workload] interactive_ms` / `batch_ms` | — | 100 / 10000 | plan-time classification by estimated CPU ms; also the class time budgets (a query running past 2× its budget is demoted one class) |
| `[workload] latency_target_ms` / `controller_interval_ms` | — | 250 / 1000 | AIMD: batch slots −1 per interval while interactive p95 > target and CPU > 90%, +1 when below target and CPU < 70% |
| `[workload] aging_ms` / `memory_floor_bytes` | — | 500 / 1 MiB | fair-queue aging (+1 priority step per interval waited); free query-pool memory required to admit a query |
| `[workload] tenant_classes` | — | none | `{ tenant = "batch" }`: operator-assigned class per tenant (a request can only lower its class, never raise it) |
| `[limits] plan_cache_entries` / `plan_cache_bytes` | — | 10000 / 64 MiB | plan cache bounds (0 disables): repeated query texts skip parse and plan |
| `[limits] scan_threads` | — | effective CPUs | threads of the shared scan worker pool (1–256), fixed at startup; queries scan on their own thread plus pool tasks, never on threads of their own |
| `[storage] group_commit_max_delay_ms` | — | 2 | upper bound (0–100 ms) of the group-commit wait (durability `group_commit`) |
| `[storage] group_commit_adaptive` | — | true | wait only when more writers are expected: no wait at low arrival rate; otherwise up to min(fsync latency, max delay), stopping when the group is complete (spec STRATA-SYS-07-004). `false` always waits the full delay |
| `[storage] wal_format_version` | — | 3 | WAL format written: 3 (columnar, LZ4-compressed batch payloads; spec STRATA-SYS-07-002) or 2 (row payloads, readable by the previous release; use it for a rollback window, runbooks/upgrade.md) |
| `[storage] io_max_inflight_per_device` | — | 128 | I/O calls (reads, writes, fsyncs) in flight per device (1–4096; spec STRATA-SYS-04-008). Callers wait for a permit beyond it |
| `[limits] result_cache_bytes` | — | 0 (off) | whole-query result cache for requests with `use_query_cache: true` (ADR-0046); charged to and capped at the cache memory region |
| `[limits] partial_cache_bytes` | — | 0 (off) | per-segment partial aggregate cache (ADR-0045): repeated aggregate queries reuse each unchanged segment's partial; charged to and capped at the cache memory region |
| `[storage] column_cache_bytes` | — | 0 (off) | decoded segment column cache (SLRU, scan resistant), charged to the cache memory region and capped at it; useful when the same queries repeat over the same segments |
| `[storage] merge_max_write_bytes_per_sec` | — | automatic | write-rate limit of compaction, retention rewrites, upgrades and index rebuilds (bytes/s; 0 = unlimited; at least 1 MiB/s when set). Automatic: 50% of the device write bandwidth measured from flushes (64 MiB/s until a flush of at least 4 MiB was measured; never below 8 MiB/s), ×4 while no query runs or waits and nothing is ingested. Flushes are never throttled, and a paced rewrite finishes at full speed when a flush is due, a flush, backup or retention call waits for it, or at shutdown. Settable live: `PUT /api/v1/admin/compaction/throttle` (ADR-0059) |
| `[storage] old_segments_lifetime_s` | — | 480 | seconds a replaced segment file is kept after its last reader (0–86400; spec `old_parts_lifetime`); disk is freed that much later after compaction or retention |
| `[storage] max_open_files` | — | 50% of the soft `RLIMIT_NOFILE` | segment files kept open (LRU; at least 16); cold files are closed and reopened on demand. The server first raises the soft limit to the hard limit |
| `[limits] net_threads` | — | effective CPUs | async network runtime threads (`sx-net-NN`) |
| `[limits] blocking_threads` | — | rest of the budget, at most ingest + query permits | maximum `sx-blk-NN` threads running commits, queries and admin operations (started on demand); at least 2 |

**Thread budget (spec STRATA-SYS-03-014).** `net + scan + blocking + 7` (main,
`sx-maint-00`, the WAL sync thread `sx-maint-wal` of `async` durability, the query
log's `sx-maint-01` and writer `sx-maint-02`, 2 reserved
tokio blocking threads) must not exceed
`2 × effective_cpus + 32`. The server refuses to start otherwise; the effective
plan is printed at startup and by `strata-server config`, and live
threads are listed at `GET /api/v1/admin/threads`.

**Effective CPUs and memory (spec STRATA-SYS-02-027/028, ADR-0057).** Defaults
are sized from the limits the server runs under, not from host totals:
- **CPUs:** `min(affinity, cpuset.cpus.effective, floor(cpu.max))`, at
  least 1. A container with `--cpus=3.5` on a 16-CPU host gets 3 scan
  threads, 3 net threads, a budget of `2 × 3 + 32`, and a default query
  parallelism of 3. The tightest `cpu.max` of the server's cgroup and its
  ancestors applies (a slice's quota counts).
- **Memory:** the budget's base is the smallest `memory.max` or
  `memory.high` of the cgroup and its ancestors (then 0.80 of it). Above
  `memory.high` the kernel throttles and reclaims, so the budget stays
  below it.
- **`io.max`:** read and reported (startup log, `GET /api/v1/admin/threads`,
  `strata doctor host`); no engine pool is sized from it yet.

Limits are read once at startup: restart the server after changing a
container's CPU or memory limits. The startup line `effective resource limits`
shows what was read.
| `[limits] max_query_timeout_ms` / `max_query_rows` | — | 60 000 / 100 000 | per-request caps |
| `[storage] memtable_max_bytes` | — | 64 MiB | flush threshold |
| `[storage] wal_segment_max_bytes` | — | 64 MiB | |
| `[storage] disk_reserve_bytes` / `disk_reserve_ratio` | — | 512 MiB / 0.02 | writes pause below the reserve |
| `[storage] default_retention_days` | flag | keep forever | per-tenant policies override |
| `[storage] bloom_attribute_keys` | — | request_id, user_id, session_id, correlation_id | new segments; `strata indexes rebuild` applies it to existing ones |
| `[storage] ngram_index` | — | true | trigram filters on `body` prune `LIKE`/`ILIKE` scans; new segments only |
| `[storage] ngram_attribute_keys` | — | none | string attributes indexed the same way; new segments only |
| `[storage] column_stats` | — | true | per-segment min/max, presence and null counts per column: pruning and top-k skipping (ADR-0048); new segments, `strata indexes rebuild` for existing ones |
| `[storage] column_sketches` | — | true | per-segment NDV sketches, most common values and histograms for cardinality estimates (ADR-0049); never used to prune; costs a median ≈ 15% of flush time (report 2026-12-03-cardinality-estimation); new segments, `strata indexes rebuild` for existing ones |
| `[encryption] key_file` | `STRATADB_KEY_FILE`, `--key-file` | none | enables encryption at rest (ADR-0024, runbooks/encryption.md); restart required |
| `[backup] dir` | `STRATADB_BACKUP_DIR` | none | enables HTTP backups |
| `[security] insecure_allow_remote_without_tls` | flag | false | dev only |
| `[memory] max_server_memory_bytes` / `max_server_memory_ratio` | — | 0.80 of the cgroup limit (smallest `memory.max` / `memory.high`), or of physical memory | process memory budget; the bytes setting (at least 256 MiB) overrides the ratio (0.1–0.95) |
| `[memory] ingest_memory_ratio` | — | 0.10 | memtables. A full region stalls writes until a flush frees memory, then refuses them, retryably and before the WAL append. `memtable_max_bytes` is capped at a quarter of it |
| `[memory] cache_memory_ratio` | — | 0.30 | caches: decoded columns, partial aggregates and results (evictable), and index filters (not evictable) |
| `[memory] cache_min_ratio` | — | 0.25 | share of the cache region the evictable caches keep under memory pressure (0–1). The rest is lent to queries, ingest and merges on demand: a reservation that does not fit the process budget shrinks the caches first (ADR-0058) |
| `[memory] memory_pressure_watermark` | — | 0.90 | shrink the caches to their minimum when the cgroup's working set (`memory.current − inactive_file`, so clean page cache does not count) reaches this share of `min(memory.max, memory.high)` (0.5–0.99), or when memory PSI `some avg10` ≥ 10%; checked every second |
| `[memory] merge_memory_ratio` | — | 0.10 | compaction and retention rewrites; compaction is postponed when it is full |
| `[memory] max_query_memory_bytes` | — | min(10 GiB, query pool) | per-query limit (at least 64 MiB). The query pool is what remains after 2% control and the three shares above, and must be at least 10% |
| `[memory] memory_wait_timeout_ms` | — | 0 | how long a query waits for memory before failing (0 = fail fast; at most 600 000) |
| `[memory] untracked_warn_ratio` | — | 0.10 | warn when resident memory exceeds tracked memory by this share of RSS (64 MiB floor) or by 4 GiB |
| `[quotas] default_query_memory_bytes`, `[quotas.tenants.<id>] query_memory_bytes` | — | unlimited within the pool | memory all of a tenant's running queries may hold |
| `[observability] query_log` | — | true | record every query in `system.query_log` (stored under `<data_dir>/system/query_log`, tenant-scoped; spec `obs.query_log`) |
| `[observability] query_log_flush_ms` | — | 7500 | buffering before entries are written (10–600 000); a crash loses at most this interval's entries |
| `[observability] query_log_retention_days` | — | 7 | entries older than this are deleted (1–3650) |
| `[observability] query_log_queue` | — | 10 000 | entries buffered at most (1–1 000 000); more are dropped and counted |

| `[quotas] default_ingest_events_per_sec`, `default_ingest_burst_events`, `default_storage_bytes` | — | unlimited | per-tenant limits |
| `[quotas.tenants.<id>] ingest_events_per_sec`, `ingest_burst_events`, `storage_bytes` | — | inherit defaults | field-wise override |
| log level | `STRATADB_LOG` | `info` | tracing filter syntax, e.g. `info,access=warn` |

Unknown keys are errors. All settings require a restart. The file holds no
secrets (tokens live in `<data_dir>/auth/tokens.json`, TLS keys are referenced by path).
