# ADR-0067: System tables built for a query

- **Status:** Accepted
- **Date:** 2026-12-26
- **Spec references:** §17 (system tables), STRATA-SYS-17-005 (snapshots),
  STRATA-SYS-11-010 (workload statistics); ADR-0028 (Catalog, ScanSource),
  ADR-0029 (`system.query_log`)
- **Format:** none.

## Context
`system.query_log` was the only system table. It is stored as events, so it has
the event columns and everything that works for `logs` works for it. What the
server knows about itself (segments, snapshots, admission, metrics, versions)
was only on separate HTTP endpoints: it could not be filtered, sorted or summed,
and a tenant could not see its own segments at all.

## Problem
- These facts are not events and are not stored. Their columns are not the
  event columns.
- ADR-0029 rejected a second executor path. WHERE, ORDER BY, aggregates,
  budgets, admission, timeouts, pagination and `EXPLAIN` must be the ones that
  exist.
- Some of the facts are about the whole server. A tenant that can query must
  not learn through SQL what the endpoints refuse to tell it.
- Queries over `logs` must not become slower.

## Options considered
1. Map the facts to events (`event_time`, `body`, `attributes['rows']`). No
   change in the parser, but wrong names, no types, and no help from the schema.
2. Store them as events every few seconds, like the query log. Writes, disk
   space and retention for facts that are only wanted now, and stale answers.
3. A schema object for each table, passed through parser, planner and executor.
   Every place that names an event column changes, for tables of a few hundred
   rows.
4. One more kind of column reference for the tables that are built, served by a
   `ScanSource` in memory.

## Decision
Option 4.

### Names
- `Table` lists all tables; `stratadb_query::systable` holds their columns, with
  type and description. `system.columns` and `GET /api/v1/schema` are made from
  the same list.
- The parser looks ahead for the table in `FROM` before it reads the select
  list, because the table decides what the names mean. In a built table a name
  is `ColumnRef::Field(name, type)`, and a name the table does not have is an
  error that lists its columns. An unknown table is reported before the names in
  the select list. For `logs` and `system.query_log` name resolution is as
  before.
- The type is used where the types of event columns are: a comparison with a
  literal of the wrong type is an error when the query is planned.

### Rows
- `systable::Rows` is a `ScanSource` over typed columns in memory. The executor
  asks it for a `Field` by name, as it asks a segment for a shredded attribute
  key; that path already has predicates, dictionaries, aggregation in place and
  late materialization. No operator is new.
- `Snapshot::built` wraps such a source in the type that the executor reads
  tables from. It pins no segment and is not in the list of open snapshots.
- The rows are made once for a query, after admission, from one view: one
  snapshot of the engine, one report, one text of metrics. They count against the
  memory of the query.
- A row whose cells do not fit the columns is an internal error, not a wrong
  answer.

### Who may read what
- The rows of `system.parts` come from the segments of a snapshot of the caller's
  tenant; `parts()` refuses a snapshot of another one, and the source refuses to
  be read for another one.
- `system.snapshots`, `system.workload_stats` and `system.metrics` need
  `cluster.read`, as their endpoints do. The check is made with the same
  function, so the error and the audit record are the same. It is made for each
  query, before admission, also for `EXPLAIN` and when the plan comes from the
  plan cache.
- The right to read is a value (`systables::Access`) that only that check makes,
  and the catalog cannot build a system table without it.
- `system.snapshots` gives the tenant and the holder of the caller's own
  snapshots only. This is stricter than the endpoint: the result of a query is
  copied, exported and shown more widely than an operator's endpoint.
- `system.build_info` is as public as `/version`, with the commit added.
- There are no paths. `PartInfo` has no field for one.

### Caches
- The result cache is skipped for built tables: their rows change without a
  write, so no version of the data tells an old result from a new one. The
  partial aggregate cache asks a source for a permanent identity, which this
  source does not have. `Snapshot::identity` of a built table is different at
  every call, as a second barrier.
- The plan cache keeps plans, which depend on the text only.

### Without a server
A bare `Snapshot` is a catalog of `logs`, `system.build_info`, `system.parts` and
`system.columns`. The others are `unsupported`, with a message that says why.

## Consequences
- A new table is a list of columns, a function that makes the rows and a line in
  the permission list.
- Names of columns are part of the interface from now on. Columns can be added;
  renaming or removing one breaks queries.
- `SELECT *` and the message for an unknown table change when a table or a column
  is added.
- `system.metrics` formats and parses the text of the endpoint for each query.
  That is a few hundred lines, and it keeps one list of metrics in one place.
- `EXPLAIN` over `system.query_log` said `Scan: logs`; it now names the table.
- Queries over built tables have no estimate: they start in the smallest class,
  and do not count in the histograms of estimation errors.

## Alternatives rejected
- **Rows for all tenants with the tenant's name for `cluster.read`:** the
  endpoint does it, but a table is easy to export. The endpoint stays the place
  for that.
- **`labels` as a map:** `labels['class']` would need subscripts on columns that
  are not `attributes`. `LIKE` on the text is enough for now.
- **Hiding tables that the token may not read from the schema:** then nobody
  finds out which permission is missing.

## Evidence
- `crates/stratadb-query/tests/system_tables.rs`: planner, executor and every
  switch of it, limits, pagination, caches, tenants, errors.
- `apps/stratadb-server/tests/system_tables.rs`: tenants, permissions, audit,
  equality with the endpoints, schema.
- `apps/stratadb-cli/tests/system_tables.rs`: without a server.

## Revisit conditions
- A table with more rows than fit in the memory of a query (events per part,
  a history of merges): it needs a source that reads in parts, or storage as
  events.
- A second table that needs subscripts.
