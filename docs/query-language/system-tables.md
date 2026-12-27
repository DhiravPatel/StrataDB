# System tables

Tables named `system.*` describe the server and the caller's data. They are
read with ordinary queries: `WHERE`, `ORDER BY`, `LIMIT`, `GROUP BY`,
aggregates, `EXPLAIN`, pagination, streaming, limits, admission and timeouts
work as for `logs`. Nothing can be written to them: StrataQL has no such
statement.

| Table | One row for each | Needs besides `query` | Without a server |
|-------|------------------|-----------------------|------------------|
| `system.query_log` | query the tenant ran | — | no |
| `system.build_info` | the running program (one row) | — | yes |
| `system.parts` | segment file of the tenant | — | yes, those of `logs` |
| `system.snapshots` | open snapshot of the server | `cluster.read` | no |
| `system.workload_stats` | workload class | `cluster.read` | no |
| `system.metrics` | sample of the server's metrics | `cluster.read` | no |
| `system.columns` | column of every table | — | yes |

`system.query_log` holds events and has the columns of `logs`
([semantics](semantics.md); its attributes are in [the HTTP
API](../api/http.md#systemquery_log)). The other tables are made for each query
and have the columns below.

```sql
SELECT table_name, count(*) AS segments, sum(rows) AS rows, sum(bytes) AS bytes
FROM system.parts GROUP BY table_name;

SELECT name, labels, value FROM system.metrics
WHERE name LIKE 'stratadb_segment%' ORDER BY value DESC LIMIT 20;

SELECT name, type, description FROM system.columns
WHERE table_name = 'system.parts' ORDER BY position;
```

## Rules
- **Moment:** the rows are made once, when the query starts to run, and stay as
  they are until it ends. The next query sees new ones, and so does the next
  page of a paginated query. Rows of `system.parts` are ordered by segment id,
  so no page repeats or skips a segment that is there all the while. The rows of the
  other tables have a fixed order but no identity: if rows come or go between
  two pages (snapshots do), a page can repeat or skip one.
- **Tenants:** a query sees the segments of its own tenant only. In
  `system.snapshots`, a snapshot of another tenant is a row without the
  tenant's name and without its holder. No table holds a path, a token or a
  key.
- **Permissions:** a table with numbers of the whole server needs the
  permission of the HTTP endpoint with the same numbers, also for `EXPLAIN`.
  Without it the answer is that of the endpoint: `403 permission_denied`, and
  the refusal is audited.
- **Caches:** results over these tables never come from the result cache or the
  partial aggregate cache, also with `use_query_cache`.
- **Memory:** the rows count against the memory of the query.
- **Admission:** the planner has no estimate for these tables and treats them as
  small: a query over one starts in the class `interactive`, unless the query or
  the configuration of the tenant says otherwise. `est_rows` and `q_error` are
  null in its statistics.
- **Names:** a column belongs to its table. A name that the table does not have
  is an error that lists the columns; `attributes['key']` exists only in tables
  of events. Column names are case-insensitive.
- **Values:** a value that is not known is `NULL`, never missing. A comparison
  with a literal of the wrong type is an error, as for the columns of `logs`:
  `created_at > TIMESTAMP '2026-01-01T00:00:00Z'`.

## Without a server
`strata query`, `strata shell` and embedded use over a snapshot offer
`system.build_info` (of the `strata` program, not of the server),
`system.parts` (the segments of `logs`) and `system.columns`. The others fail
with `unsupported` and say that they need a running server.

## `system.build_info`
| Column | Type | What it holds |
|--------|------|---------------|
| `version` | string | Version of the program |
| `git_commit` | string | Commit it was built from; NULL when the build was not told |
| `wal_formats_read` | string | WAL format versions it reads |
| `wal_formats_written` | string | WAL format versions it can write ([storage] wal_format_version) |
| `segment_formats_read` | string | Segment format versions it reads |
| `segment_formats_written` | string | Segment format version it writes |
| `manifest_formats_read` | string | Manifest format versions it reads |
| `manifest_formats_written` | string | Manifest format version it writes |
| `event_encoding` | int | Version of the event encoding in WAL records |
| `features` | string | Storage features of this build, separated by commas |

`GET /api/v1/version` has the version and the formats that the server writes.
`git_commit` is what the
environment variable `STRATADB_GIT_COMMIT` held when the program was built (see
[deployment](../operations/deployment.md)).

## `system.parts`
| Column | Type | What it holds |
|--------|------|---------------|
| `table_name` | string | Table the segment belongs to: logs or system.query_log |
| `id` | int | Segment id, unique in its table |
| `rows` | int | Rows in the segment |
| `bytes` | int | Size of the segment file |
| `min_event_time` | timestamp | Oldest event time in it |
| `max_event_time` | timestamp | Newest event time in it |
| `min_seq` | int | Smallest commit sequence number in it |
| `max_seq` | int | Largest commit sequence number in it |
| `format_version` | int | Segment format version of the file |
| `indexes` | string | Kinds of index in the file, separated by commas: bloom, ngram, stats, sketch |
| `encrypted` | bool | Whether the file is encrypted at rest |
| `created_at` | timestamp | When the file was written |

Rows still in memory are in no segment: `sum(rows)` can be lower than
`count(*)` over the table. `bytes` is the size of the file, so it is what the
segments of the tenant take on disk, without the WAL.

## `system.snapshots`
| Column | Type | What it holds |
|--------|------|---------------|
| `table_name` | string | Table the snapshot reads: logs or system.query_log |
| `id` | int | Snapshot id, unique in its table |
| `own` | bool | Whether it belongs to the caller's tenant; the tenant and the holder are only given then |
| `tenant` | string | The caller's tenant, or NULL |
| `holder` | string | What holds it, such as query:<query_id> |
| `created_at` | timestamp | When it was taken |
| `age_ms` | int | Its age in milliseconds |
| `segments` | int | Segments it can see |
| `obsolete_segments_pinned` | int | Replaced segments it keeps on disk |
| `obsolete_bytes_pinned` | int | Bytes of these segments |

Taken from `GET /api/v1/admin/snapshots`, which also has totals and names the
tenants. The query that reads the table holds no snapshot of `logs` itself.

## `system.workload_stats`
| Column | Type | What it holds |
|--------|------|---------------|
| `class` | string | Workload class: interactive, normal or batch |
| `slots` | int | Queries of the class that may run at once now |
| `configured_slots` | int | Slots before the controller's adjustment |
| `running` | int | Queries running |
| `queued` | int | Queries waiting for a slot |
| `arrivals_total` | int | Queries that arrived since start |
| `admitted_total` | int | Queries that got a slot |
| `rejected_queue_full_total` | int | Queries refused because the queue was full |
| `rejected_overloaded_total` | int | Queries refused because the server was overloaded |
| `queue_timeouts_total` | int | Queries that waited too long in the queue |
| `cancelled_queued_total` | int | Queries cancelled while they waited |
| `demoted_total` | int | Queries moved to a lower class while they ran |
| `arrival_rate` | float | Arrivals per second in the last interval |
| `mean_service_ms` | float | Mean run time in milliseconds |
| `utilization` | float | arrival_rate x mean run time / slots |
| `queue_wait_p99_ms` | float | 99th percentile of the wait for a slot; NULL without data |
| `cpu_seconds_total` | float | CPU time of its queries |
| `server_max_concurrent_queries` | int | Slots of the server; the server_ columns are the same in every row |
| `server_running` | int | Queries running, all classes |
| `server_queued` | int | Queries waiting, all classes |
| `server_queue_max` | int | Queries that may wait at once |
| `server_cpu_utilization` | float | CPU use of the process, 0 to 1 |
| `server_cpu_throttled_intervals_total` | int | Intervals in which the CPU quota throttled the process |
| `server_batch_adjustments_total` | int | Times the controller changed the batch slots |
| `server_pressure_cpu_some_avg10` | float | CPU pressure of the host (PSI); NULL where it is not known |
| `server_pressure_memory_full_avg10` | float | Memory pressure of the host (PSI); NULL where it is not known |

Taken from `GET /api/v1/admin/workload`. The query that reads the table is
itself counted as running.

## `system.metrics`
| Column | Type | What it holds |
|--------|------|---------------|
| `name` | string | Name of the metric, as in GET /api/v1/metrics |
| `labels` | string | Its labels as they are written there, such as class="normal"; empty without labels |
| `value` | float | Value now |

Taken from the text of `GET /api/v1/metrics` ([metrics](../operations/metrics.md)),
in its order. A histogram has one row for each bucket, and `_sum` and `_count`.
`labels` is text; pick a label with `LIKE`:
`WHERE labels LIKE '%class="normal"%'`.

## `system.columns`
| Column | Type | What it holds |
|--------|------|---------------|
| `table_name` | string | Table the column belongs to |
| `position` | int | Place of the column in the table, from 1 |
| `name` | string | Name of the column |
| `type` | string | bool, int, float, string, timestamp, value (any) or map |
| `description` | string | What it holds |

`GET /api/v1/schema` gives the same columns, and says which tables the token may
read.
